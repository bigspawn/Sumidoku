//! Deterministic reconciliation of BEGIN IMMEDIATE write transactions (the CI flake mechanism of #222):
//! a deferred transaction reads first and writes later; if its snapshot has been rewritten by a
//! concurrent commit when it upgrades to a write lock, it always hits SQLITE_BUSY_SNAPSHOT
//! (extended 517, not covered by busy_timeout) — the cause of the intermittent 500s in
//! update_chapter; begin_write's IMMEDIATE transaction has no such window under the same interleaving.
mod common;

use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use std::str::FromStr;
use std::time::Duration;
use sumidoku_server::db::{begin_write, create_pool, is_sqlite_busy};

async fn migrated_pool() -> (tempfile::TempDir, sqlx::SqlitePool) {
	let tmp = tempfile::tempdir().expect("tempdir");
	let url = format!("sqlite://{}", tmp.path().join("t.db").display());
	let pool = create_pool(&url).await.expect("create pool");
	sqlx::query("INSERT INTO setting (key, value) VALUES ('k', '0')")
		.execute(&pool)
		.await
		.expect("seed row");
	(tmp, pool)
}

/// Concurrent committer: another connection rewrites the seed row (the same role as the download worker's state flip)
async fn concurrent_commit(pool: &sqlx::SqlitePool) {
	sqlx::query("UPDATE setting SET value = '1' WHERE key = 'k'")
		.execute(pool)
		.await
		.expect("concurrent commit");
}

#[tokio::test]
async fn deferred_read_then_write_hits_busy_snapshot() {
	let (_tmp, pool) = migrated_pool().await;
	let mut tx = pool.begin().await.expect("deferred tx");
	let _: Option<(String,)> = sqlx::query_as("SELECT value FROM setting WHERE key = 'k'")
		.fetch_optional(&mut *tx)
		.await
		.expect("read in tx");
	concurrent_commit(&pool).await;
	let err = sqlx::query("INSERT INTO setting (key, value) VALUES ('k2', 'x')")
		.execute(&mut *tx)
		.await
		.expect_err("write on a stale snapshot must fail");
	let code = err
		.as_database_error()
		.and_then(|e| e.code())
		.expect("sqlite error code");
	assert_eq!(code.as_ref(), "517", "SQLITE_BUSY_SNAPSHOT");
	assert!(is_sqlite_busy(&err), "real driver error must be classified as busy: {err:?}");
}

#[tokio::test]
async fn immediate_write_tx_survives_the_same_interleaving() {
	let (_tmp, pool) = migrated_pool().await;
	let mut tx = begin_write(&pool).await.expect("immediate tx");
	let _: Option<(String,)> = sqlx::query_as("SELECT value FROM setting WHERE key = 'k'")
		.fetch_optional(&mut **tx)
		.await
		.expect("read in tx");
	// While the IMMEDIATE transaction holds its lock, concurrent writers just queue within busy_timeout instead of producing 500-class errors
	let other = pool.clone();
	let waiter = tokio::spawn(async move { concurrent_commit(&other).await });
	sqlx::query("INSERT INTO setting (key, value) VALUES ('k2', 'x')")
		.execute(&mut **tx)
		.await
		.expect("immediate tx write must succeed");
	tx.commit().await.expect("commit");
	waiter.await.expect("concurrent writer settles");
}

async fn write_pool(
	dir: &std::path::Path,
	name: &str,
	busy_ms: u64,
	max_connections: u32,
) -> sqlx::SqlitePool {
	let url = format!("sqlite://{}", dir.join(name).display());
	let options = SqliteConnectOptions::from_str(&url)
		.expect("database url")
		.create_if_missing(true)
		.journal_mode(SqliteJournalMode::Wal)
		.synchronous(SqliteSynchronous::Normal)
		.busy_timeout(Duration::from_millis(busy_ms))
		.foreign_keys(true);
	let pool = SqlitePoolOptions::new()
		.max_connections(max_connections)
		.connect_with(options)
		.await
		.expect("pool");
	sqlx::query("CREATE TABLE IF NOT EXISTS gate_row (id INTEGER PRIMARY KEY AUTOINCREMENT, value TEXT NOT NULL)")
		.execute(&pool)
		.await
		.expect("test schema");
	pool
}

async fn count_rows(pool: &sqlx::SqlitePool) -> i64 {
	sqlx::query_scalar("SELECT COUNT(*) FROM gate_row")
		.fetch_one(pool)
		.await
		.expect("row count")
}

#[tokio::test]
async fn write_gate_serializes_writers_and_releases_after_commit() {
	let tmp = tempfile::tempdir().expect("tempdir");
	let pool = write_pool(tmp.path(), "serial.db", 0, 4).await;
	let mut first = begin_write(&pool).await.expect("first writer");
	sqlx::query("INSERT INTO gate_row (value) VALUES ('first')")
		.execute(&mut **first)
		.await
		.expect("insert in first");
	let pool_b = pool.clone();
	let mut second = tokio::spawn(async move { begin_write(&pool_b).await });
	let pending = tokio::time::timeout(Duration::from_millis(600), &mut second).await;
	assert!(pending.is_err(), "second writer must stay pending behind the gate, not complete or fail with SQLITE_BUSY");
	let visible = count_rows(&pool).await;
	assert_eq!(visible, 0, "readers must not see the uncommitted first write");
	first.commit().await.expect("commit first");
	let second = tokio::time::timeout(Duration::from_secs(2), second)
		.await
		.expect("second writer completes once the gate is released")
		.expect("second writer task")
		.expect("second begin_write");
	second.rollback().await.expect("rollback second");
	assert_eq!(count_rows(&pool).await, 1);
	pool.close().await;
}

#[tokio::test]
async fn concurrent_begin_write_tasks_all_commit_without_busy() {
	let tmp = tempfile::tempdir().expect("tempdir");
	let pool = write_pool(tmp.path(), "concurrent.db", 0, 4).await;
	let mut tasks = Vec::new();
	for index in 0..8 {
		let pool = pool.clone();
		tasks.push(tokio::spawn(async move {
			let mut tx = begin_write(&pool).await.expect("begin_write");
			tokio::task::yield_now().await;
			sqlx::query("INSERT INTO gate_row (value) VALUES (?)")
				.bind(format!("row-{index}"))
				.execute(&mut **tx)
				.await
				.expect("insert");
			tokio::task::yield_now().await;
			tx.commit().await.expect("commit");
		}));
	}
	for task in tasks {
		tokio::time::timeout(Duration::from_secs(5), task)
			.await
			.expect("writer finishes in time")
			.expect("writer task");
	}
	assert_eq!(count_rows(&pool).await, 8);
	pool.close().await;
}

#[tokio::test]
async fn dropping_write_tx_rolls_back_its_insert_and_releases_gate() {
	let tmp = tempfile::tempdir().expect("tempdir");
	let pool = write_pool(tmp.path(), "drop.db", 0, 1).await;
	let mut tx = begin_write(&pool).await.expect("first writer");
	sqlx::query("INSERT INTO gate_row (value) VALUES ('dropped')")
		.execute(&mut **tx)
		.await
		.expect("insert");
	drop(tx);
	let mut next = tokio::time::timeout(Duration::from_secs(2), begin_write(&pool))
		.await
		.expect("dropping releases the gate")
		.expect("next writer");
	let inside = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM gate_row")
		.fetch_one(&mut **next)
		.await
		.expect("count inside next tx");
	assert_eq!(inside, 0, "implicit drop must roll back the insert");
	next.commit().await.expect("commit empty tx");
	assert_eq!(count_rows(&pool).await, 0);
	pool.close().await;
}

#[tokio::test]
async fn explicit_rollback_discards_insert_and_releases_gate() {
	let tmp = tempfile::tempdir().expect("tempdir");
	let pool = write_pool(tmp.path(), "rollback.db", 0, 1).await;
	let mut tx = begin_write(&pool).await.expect("first writer");
	sqlx::query("INSERT INTO gate_row (value) VALUES ('rolled-back')")
		.execute(&mut **tx)
		.await
		.expect("insert");
	tx.rollback().await.expect("rollback");
	let next = tokio::time::timeout(Duration::from_secs(2), begin_write(&pool))
		.await
		.expect("rollback releases the gate")
		.expect("next writer");
	next.rollback().await.expect("rollback next");
	assert_eq!(count_rows(&pool).await, 0);
	pool.close().await;
}

#[tokio::test]
async fn write_gate_is_per_database_file() {
	let tmp = tempfile::tempdir().expect("tempdir");
	let pool_a = write_pool(tmp.path(), "a.db", 0, 1).await;
	let pool_b = write_pool(tmp.path(), "b.db", 0, 1).await;
	let pool_a_other = write_pool(tmp.path(), "a.db", 0, 1).await;
	let held = begin_write(&pool_a).await.expect("writer on a");
	let mut same_file = tokio::spawn(async move { begin_write(&pool_a_other).await });
	let other_file = tokio::time::timeout(Duration::from_millis(500), begin_write(&pool_b))
		.await
		.expect("different database must not wait for the gate")
		.expect("writer on b");
	other_file.rollback().await.expect("rollback b");
	let same_pending = tokio::time::timeout(Duration::from_millis(600), &mut same_file).await;
	assert!(same_pending.is_err(), "another pool on the same file must share the gate");
	held.rollback().await.expect("rollback a");
	let same_file = tokio::time::timeout(Duration::from_secs(2), same_file)
		.await
		.expect("shared gate releases")
		.expect("task")
		.expect("writer on a other pool");
	same_file.rollback().await.expect("rollback a other");
	pool_a.close().await;
	pool_b.close().await;
}

#[tokio::test]
async fn aborting_waiting_writer_does_not_leak_the_gate() {
	let tmp = tempfile::tempdir().expect("tempdir");
	let pool = write_pool(tmp.path(), "cancel.db", 0, 2).await;
	let mut first = begin_write(&pool).await.expect("first writer");
	sqlx::query("INSERT INTO gate_row (value) VALUES ('first')")
		.execute(&mut **first)
		.await
		.expect("insert in first");
	let pool_b = pool.clone();
	let blocked = tokio::spawn(async move { begin_write(&pool_b).await });
	tokio::time::sleep(Duration::from_millis(50)).await;
	blocked.abort();
	let _ = blocked.await;
	first.commit().await.expect("commit first");
	let mut next = tokio::time::timeout(Duration::from_secs(2), begin_write(&pool))
		.await
		.expect("aborted waiter must not leak the gate")
		.expect("next writer");
	sqlx::query("INSERT INTO gate_row (value) VALUES ('second')")
		.execute(&mut **next)
		.await
		.expect("insert in next");
	next.commit().await.expect("commit next");
	assert_eq!(count_rows(&pool).await, 2);
	pool.close().await;
}

#[cfg(unix)]
#[tokio::test]
async fn write_gate_is_shared_through_a_symlinked_path() {
	let tmp = tempfile::tempdir().expect("tempdir");
	let real = tmp.path().join("real.db");
	let pool_real = write_pool(tmp.path(), "real.db", 0, 1).await;
	std::os::unix::fs::symlink(&real, tmp.path().join("alias.db")).expect("symlink");
	let pool_link = write_pool(tmp.path(), "alias.db", 0, 1).await;
	let held = begin_write(&pool_real).await.expect("writer on real path");
	let mut via_link = tokio::spawn(async move { begin_write(&pool_link).await });
	let pending = tokio::time::timeout(Duration::from_millis(600), &mut via_link).await;
	assert!(pending.is_err(), "symlinked path must share the per-file gate");
	held.rollback().await.expect("rollback real");
	let via_link = tokio::time::timeout(Duration::from_secs(2), via_link)
		.await
		.expect("shared gate releases")
		.expect("task")
		.expect("writer via symlink");
	via_link.rollback().await.expect("rollback via symlink");
	pool_real.close().await;
}

#[tokio::test]
async fn begin_write_retries_after_transient_external_write_lock() {
	let tmp = tempfile::tempdir().expect("tempdir");
	let pool = write_pool(tmp.path(), "retry.db", 0, 2).await;
	let mut conn = pool.acquire().await.expect("raw connection");
	sqlx::query("BEGIN IMMEDIATE")
		.execute(&mut *conn)
		.await
		.expect("external write lock");
	let pool_b = pool.clone();
	let mut writer = tokio::spawn(async move { begin_write(&pool_b).await });
	tokio::time::sleep(Duration::from_millis(50)).await;
	sqlx::query("COMMIT").execute(&mut *conn).await.expect("release write lock");
	drop(conn);
	let tx = tokio::time::timeout(Duration::from_secs(2), &mut writer)
		.await
		.expect("begin_write retries past the short lock")
		.expect("writer task")
		.expect("write tx after external lock released");
	tx.rollback().await.expect("rollback");
	pool.close().await;
}

#[derive(Debug)]
struct FakeDatabaseError {
	code: String,
}

impl std::fmt::Display for FakeDatabaseError {
	fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(formatter, "fake sqlite error {}", self.code)
	}
}

impl std::error::Error for FakeDatabaseError {}

impl sqlx::error::DatabaseError for FakeDatabaseError {
	fn message(&self) -> &str {
		"fake sqlite error"
	}

	fn code(&self) -> Option<std::borrow::Cow<'_, str>> {
		Some(self.code.as_str().into())
	}

	fn kind(&self) -> sqlx::error::ErrorKind {
		sqlx::error::ErrorKind::Other
	}

	fn as_error(&self) -> &(dyn std::error::Error + Send + Sync + 'static) {
		self
	}

	fn as_error_mut(&mut self) -> &mut (dyn std::error::Error + Send + Sync + 'static) {
		self
	}

	fn into_error(self: Box<Self>) -> Box<dyn std::error::Error + Send + Sync + 'static> {
		self
	}
}

fn fake_database_error(code: &str) -> sqlx::Error {
	sqlx::Error::Database(Box::new(FakeDatabaseError { code: code.to_string() }))
}

#[test]
fn is_sqlite_busy_matches_only_the_busy_code_family() {
	for code in ["5", "517", "261", "773"] {
		assert!(is_sqlite_busy(&fake_database_error(code)), "code {code} must count as busy");
	}
	for code in ["6", "262", "518", "1", "19", "2067"] {
		assert!(!is_sqlite_busy(&fake_database_error(code)), "code {code} must not count as busy");
	}
	assert!(!is_sqlite_busy(&sqlx::Error::RowNotFound));
	assert!(!is_sqlite_busy(&fake_database_error("not-a-code")));
}

#[tokio::test]
async fn pool_waits_30_seconds_for_a_locked_database() {
	let (_tmp, pool) = migrated_pool().await;
	let millis: i64 = sqlx::query_scalar("PRAGMA busy_timeout")
		.fetch_one(&pool)
		.await
		.expect("busy_timeout");
	assert_eq!(millis, 30_000);
}
