//! Persistent accounting and clearing for derived chapter page caches.

use crate::db::WriteQuery;
use crate::error::ApiResult;
use crate::model::unix_now;
use serde::Serialize;
use sqlx::SqlitePool;
use std::collections::HashMap;
use std::path::Path;
use std::time::{Duration, Instant};

pub const DEFAULT_MAX_BYTES: i64 = 2 * 1024 * 1024 * 1024;
pub const MIN_MAX_BYTES: i64 = 0;

/// Byte split of one chapter's (or an aggregate's) cache usage. The total `bytes`
/// column always equals the sum of these components.
#[derive(Debug, Default, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChapterCacheBreakdown {
	pub page_bytes: i64,
	pub original_bytes: i64,
	pub blob_bytes: i64,
	pub opds_bytes: i64,
}

impl ChapterCacheBreakdown {
	fn total(&self) -> i64 {
		self
			.page_bytes
			.saturating_add(self.original_bytes)
			.saturating_add(self.blob_bytes)
			.saturating_add(self.opds_bytes)
	}
}

/// Per-source aggregate of the chapter cache, for scoped reporting and clearing.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChapterCacheSourceStats {
	pub source_id: i64,
	pub source_name: String,
	pub used_bytes: i64,
	pub chapter_count: i64,
	pub breakdown: ChapterCacheBreakdown,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChapterCacheStats {
	pub enabled: bool,
	pub max_bytes: i64,
	pub used_bytes: i64,
	pub chapter_count: i64,
	pub last_error: Option<String>,
	pub cache_revision: i64,
	pub breakdown: ChapterCacheBreakdown,
	pub sources: Vec<ChapterCacheSourceStats>,
}

/// Revision is stable between rebuilds and changes whenever that chapter's cache is cleared.
pub async fn chapter_revision(pool: &SqlitePool, chapter_id: i64) -> ApiResult<i64> {
	let revision: Option<i64> =
		sqlx::query_scalar("SELECT revision FROM chapter_cache_state WHERE chapter_id = ?")
			.bind(chapter_id)
			.fetch_optional(pool)
			.await?;
	if let Some(revision) = revision {
		Ok(revision)
	} else {
		Ok(
			sqlx::query_scalar("SELECT revision FROM chapter_cache_meta WHERE id=1")
				.fetch_one(pool)
				.await?,
		)
	}
}

pub async fn publish_chapter(state: &std::sync::Arc<crate::state::AppState>, chapter_id: i64) -> ApiResult<()> {
	let accounting_lock = state.chapter_accounting_lock(chapter_id).await;
	let _accounting = accounting_lock.lock().await;
	let pool = &state.pool;
	let blobs = state.config.page_blobs_dir();
	let opds = state.config.opds_cbz_dir();
	let pages: i64 = sqlx::query_scalar(
		"SELECT coalesce(sum(length(CAST(content AS BLOB))),0) FROM page WHERE chapter_id=?",
	)
	.bind(chapter_id)
	.fetch_one(pool)
	.await?;
	let (original_bytes, blob_bytes, opds_bytes) =
		chapter_disk_breakdown(blobs.clone(), opds.clone(), chapter_id).await?;
	let mut tx = crate::db::begin_write(pool).await?;
	let revision: i64 = sqlx::query_scalar(
		"UPDATE chapter_cache_meta SET revision=revision+1 WHERE id=1 RETURNING revision",
	)
	.fetch_one(&mut **tx)
	.await?;
	let breakdown = ChapterCacheBreakdown {
		page_bytes: pages,
		original_bytes,
		blob_bytes,
		opds_bytes,
	};
	let bytes = breakdown.total();
	sqlx::query("INSERT INTO chapter_cache_state(chapter_id,bytes,page_bytes,original_bytes,blob_bytes,opds_bytes,accessed_at,revision) VALUES (?,?,?,?,?,?,?,?) ON CONFLICT(chapter_id) DO UPDATE SET bytes=excluded.bytes, page_bytes=excluded.page_bytes, original_bytes=excluded.original_bytes, blob_bytes=excluded.blob_bytes, opds_bytes=excluded.opds_bytes, accessed_at=excluded.accessed_at, revision=excluded.revision, last_error=NULL")
		.bind(chapter_id).bind(bytes).bind(breakdown.page_bytes).bind(breakdown.original_bytes).bind(breakdown.blob_bytes).bind(breakdown.opds_bytes).bind(unix_now()).bind(revision).execute(&mut **tx).await?;
	tx.commit().await?;
	Ok(())
}

type CancelCheck = dyn Fn() -> bool + Send + Sync;

fn tree_bytes(path: &Path) -> std::io::Result<i64> {
	tree_bytes_cancellable(path, &|| false)
}

fn tree_bytes_cancellable(path: &Path, is_cancelled: &CancelCheck) -> std::io::Result<i64> {
	match std::fs::symlink_metadata(path) {
		Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => return Ok(0),
		Ok(_) => {}
		Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
		Err(error) => return Err(error),
	}
	let entries = match std::fs::read_dir(path) {
		Ok(entries) => entries,
		Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
		Err(error) => return Err(error),
	};
	let mut bytes = 0i64;
	for entry in entries {
		if is_cancelled() {
			break;
		}
		let entry = entry?;
		let kind = entry.file_type()?;
		if kind.is_symlink() {
			continue;
		}
		if kind.is_dir() {
			bytes = bytes.saturating_add(tree_bytes_cancellable(&entry.path(), is_cancelled)?);
		} else {
			bytes = bytes.saturating_add(entry.metadata()?.len().min(i64::MAX as u64) as i64);
		}
	}
	Ok(bytes)
}

/// Disk usage of one chapter split into remote originals, materialized local image blobs
/// and the OPDS archive. The originals tree lives inside the blob directory, so its bytes
/// are subtracted from the blob total.
pub(crate) fn chapter_disk_breakdown_blocking(
	blobs: &Path,
	opds: &Path,
	id: i64,
) -> std::io::Result<(i64, i64, i64)> {
	let chapter_dir = blobs.join(id.to_string());
	let blob_total = tree_bytes(&chapter_dir)?;
	let original_bytes = tree_bytes(&chapter_dir.join("originals"))?;
	let path = opds.join(id.to_string());
	let archive_bytes = match std::fs::symlink_metadata(&path) {
		Ok(meta) if meta.file_type().is_symlink() => 0,
		Ok(meta) if meta.is_dir() => tree_bytes(&path)?,
		Ok(meta) => meta.len().min(i64::MAX as u64) as i64,
		Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
		Err(error) => return Err(error),
	};
	Ok((
		original_bytes,
		blob_total.saturating_sub(original_bytes),
		archive_bytes,
	))
}

/// Test-only convenience wrapper over the breakdown scan.
#[cfg(test)]
pub(crate) fn chapter_disk_bytes_blocking(blobs: &Path, opds: &Path, id: i64) -> std::io::Result<i64> {
	let (originals, blobs, opds) = chapter_disk_breakdown_blocking(blobs, opds, id)?;
	Ok(originals.saturating_add(blobs).saturating_add(opds))
}

async fn chapter_disk_breakdown(
	blobs: std::path::PathBuf,
	opds: std::path::PathBuf,
	id: i64,
) -> ApiResult<(i64, i64, i64)> {
	tokio::task::spawn_blocking(move || chapter_disk_breakdown_blocking(&blobs, &opds, id))
		.await
		.map_err(|error| {
			crate::error::ApiError::internal(format!("chapter cache scan failed: {error}"))
		})?
		.map_err(|error| {
			crate::error::ApiError::internal(format!("chapter cache scan failed: {error}"))
		})
}

/// Cache persistence is enabled only with a positive budget; LRU collection always runs.
pub async fn settings(pool: &SqlitePool) -> ApiResult<(bool, i64)> {
	let max_bytes = crate::settings::CHAPTER_CACHE_MAX_BYTES.get(pool).await?
		.filter(|value| *value >= 0).unwrap_or(DEFAULT_MAX_BYTES);
	Ok((max_bytes > 0, max_bytes))
}

pub async fn touch(pool: &SqlitePool, chapter_id: i64) -> ApiResult<()> {
	let _ = sqlx::query("INSERT INTO chapter_cache_state(chapter_id, bytes, accessed_at) VALUES (?, 0, ?) ON CONFLICT(chapter_id) DO UPDATE SET accessed_at=excluded.accessed_at")
		.bind(chapter_id).bind(unix_now()).execute_write(pool).await?;
	Ok(())
}

/// LRU eviction grants 300s grace, so a minute of recency staleness is harmless.
const TOUCH_DEBOUNCE: Duration = Duration::from_secs(60);
/// Bounds debounce memory independently of library size.
const TOUCH_DEBOUNCE_MAX_ENTRIES: usize = 4096;

fn touch_debounce_allows(entries: &mut HashMap<i64, Instant>, chapter_id: i64, now: Instant) -> bool {
	if entries
		.get(&chapter_id)
		.is_some_and(|last| now.saturating_duration_since(*last) < TOUCH_DEBOUNCE)
	{
		return false;
	}
	if entries.len() >= TOUCH_DEBOUNCE_MAX_ENTRIES {
		entries.retain(|_, last| now.saturating_duration_since(*last) < TOUCH_DEBOUNCE);
		if entries.len() >= TOUCH_DEBOUNCE_MAX_ENTRIES {
			entries.clear();
		}
	}
	entries.insert(chapter_id, now);
	true
}

/// Recency is advisory and must never make a readable chapter fail.
pub async fn touch_best_effort(state: &crate::state::AppState, chapter_id: i64) {
	let allowed = {
		let mut entries = state
			.chapter_touch_debounce
			.lock()
			.expect("chapter_touch_debounce lock poisoned");
		// Mark before the await so concurrent page views share one write.
		touch_debounce_allows(&mut entries, chapter_id, Instant::now())
	};
	if !allowed {
		return;
	}
	if let Err(error) = touch(&state.pool, chapter_id).await {
		// The mark stays on failure so a struggling database is not hit by every page view.
		tracing::warn!(chapter_id, "chapter cache recency update failed: {}", error.message());
	}
}

fn original_dir(state: &crate::state::AppState, chapter_id: i64, index: i64) -> std::path::PathBuf {
	state.config.page_blobs_dir().join(chapter_id.to_string()).join("originals").join(index.to_string())
}

pub fn original_identity(source_id: i64, content: &serde_json::Value) -> ApiResult<Vec<u8>> {
	serde_json::to_vec(&(source_id, content)).map_err(Into::into)
}

fn original_digest(bytes: &[u8], mime: &str, identity: &[u8]) -> String {
	use sha2::Digest;
	let mut hasher = sha2::Sha256::new();
	hasher.update(identity);
	hasher.update([0]);
	hasher.update(mime.as_bytes());
	hasher.update([0]);
	hasher.update(bytes);
	hasher.finalize().iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Serializes concurrent reader/download misses for one page. Download callers pass `persist`
/// false: they can reuse an overlapping reader's persistent/fetched result without creating cache
/// files of their own. Successful in-flight bytes live only while callers hold the weakly-indexed
/// flight Arc.
pub async fn page_original<F>(
	state: &std::sync::Arc<crate::state::AppState>,
	chapter_id: i64,
	index: i64,
	source_id: i64,
	content: &serde_json::Value,
	persist: bool,
	fetch: F,
) -> ApiResult<(Vec<u8>, String)>
where
	F: std::future::Future<Output = ApiResult<(Vec<u8>, String)>>,
{
	let identity = original_identity(source_id, content)?;
	let flight = state.chapter_original_lock(chapter_id, index).await;
	let _guard = flight.lock.lock().await;
	let enabled = settings(&state.pool).await?.0;
	if let Some(value) = flight.cached(&identity) {
		let value = (value.0.clone(), value.1.clone());
		if enabled && persist && read_page_original(state, chapter_id, index, source_id, content).await.is_none() {
			if let Err(error) = write_page_original(state, chapter_id, index, source_id, content, &value.0, &value.1).await {
				tracing::warn!(chapter_id, index, "page original cache write failed: {}", error.message());
			} else {
				let _ = enforce_limit(state).await;
			}
		}
		return Ok(value);
	}
	if let Some(value) = if enabled { read_page_original(state, chapter_id, index, source_id, content).await } else { None } {
		flight.publish(identity, value.0.clone(), value.1.clone());
		return Ok(value);
	}
	let value = fetch.await?;
	if persist && enabled {
		if let Err(error) = write_page_original(state, chapter_id, index, source_id, content, &value.0, &value.1).await {
			tracing::warn!(chapter_id, index, "page original cache write failed: {}", error.message());
		} else {
			let _ = enforce_limit(state).await;
		}
	}
	flight.publish(identity, value.0.clone(), value.1.clone());
	Ok(value)
}

/// Returns a validated exact upstream response. The caller holds the per-page original lock.
pub async fn read_page_original(
	state: &crate::state::AppState,
	chapter_id: i64,
	index: i64,
	source_id: i64,
	content: &serde_json::Value,
) -> Option<(Vec<u8>, String)> {
	let dir = original_dir(state, chapter_id, index);
	let bytes = tokio::fs::read(dir.join("bytes")).await.ok()?;
	let mime = tokio::fs::read_to_string(dir.join("mime")).await.ok()?;
	let identity = tokio::fs::read(dir.join("identity")).await.ok()?;
	let digest = tokio::fs::read_to_string(dir.join("sha256")).await.ok()?;
	if mime.is_empty() || original_identity(source_id, content).ok()?.as_slice() != identity {
		return None;
	}
	let actual = original_digest(&bytes, &mime, &identity);
	(actual == digest).then_some((bytes, mime))
}

/// Stores an exact remote page response as a staged directory. The caller holds the per-page
/// original lock and chapter cache read lease, so readers and clear/refresh cannot see partial data.
pub async fn write_page_original(
	state: &std::sync::Arc<crate::state::AppState>,
	chapter_id: i64,
	index: i64,
	source_id: i64,
	content: &serde_json::Value,
	bytes: &[u8],
	mime: &str,
) -> ApiResult<()> {
	let dir = original_dir(state, chapter_id, index);
	let parent = dir.parent().expect("originals parent");
	let staging = parent.join(format!(".{index}.staging"));
	let accounting_lock = state.chapter_accounting_lock(chapter_id).await;
	let _accounting = accounting_lock.lock().await;
	if !settings(&state.pool).await?.0 { return Ok(()); }
	let before = original_tree_bytes(dir.clone()).await?.saturating_add(original_tree_bytes(staging.clone()).await?);
	let intact = original_entry_is_intact(&dir).await;
	let identity = original_identity(source_id, content)?;
	let digest = original_digest(bytes, mime, &identity);
	let result = async {
		tokio::fs::create_dir_all(parent).await?;
		let _ = tokio::fs::remove_dir_all(&staging).await;
		tokio::fs::create_dir(&staging).await?;
		tokio::fs::write(staging.join("bytes"), bytes).await?;
		tokio::fs::write(staging.join("mime"), mime).await?;
		tokio::fs::write(staging.join("identity"), &identity).await?;
		tokio::fs::write(staging.join("sha256"), digest).await?;
		let _ = tokio::fs::remove_dir_all(&dir).await;
		tokio::fs::rename(&staging, &dir).await?;
		Ok::<(), std::io::Error>(())
	}.await;
	if result.is_err() {
		let _ = tokio::fs::remove_dir_all(&staging).await;
	}
	if intact || before == 0 {
		let after = original_tree_bytes(dir).await?.saturating_add(original_tree_bytes(staging).await?);
		update_byte_delta(state, chapter_id, after - before).await?;
	} else {
		reconcile_chapter(&state.pool, &state.config.page_blobs_dir(), &state.config.opds_cbz_dir(), chapter_id).await?;
	}
	result.map_err(|error| crate::error::ApiError::internal(format!("write page original cache: {error}")))
}

async fn update_byte_delta(state: &crate::state::AppState, chapter_id: i64, delta: i64) -> ApiResult<()> {
	sqlx::query("UPDATE chapter_cache_state SET bytes=max(0,bytes+?), original_bytes=max(0,original_bytes+?), accessed_at=? WHERE chapter_id=?")
		.bind(delta).bind(delta).bind(unix_now()).bind(chapter_id).execute_write(&state.pool).await?;
	Ok(())
}

async fn original_tree_bytes(path: std::path::PathBuf) -> ApiResult<i64> {
	tokio::task::spawn_blocking(move || tree_bytes(&path)).await
		.map_err(|error| crate::error::ApiError::internal(format!("page original accounting task failed: {error}")))?
		.map_err(|error| crate::error::ApiError::internal(format!("inspect page original cache: {error}")))
}

async fn original_entry_is_intact(dir: &Path) -> bool {
	let Ok(bytes) = tokio::fs::read(dir.join("bytes")).await else { return false; };
	let Ok(mime) = tokio::fs::read_to_string(dir.join("mime")).await else { return false; };
	let Ok(identity) = tokio::fs::read(dir.join("identity")).await else { return false; };
	let Ok(digest) = tokio::fs::read_to_string(dir.join("sha256")).await else { return false; };
	!mime.is_empty() && original_digest(&bytes, &mime, &identity) == digest
}

pub async fn reconcile_chapter(
	pool: &SqlitePool,
	blobs: &Path,
	opds: &Path,
	id: i64,
) -> ApiResult<()> {
	let pages: i64 = sqlx::query_scalar(
		"SELECT coalesce(sum(length(CAST(content AS BLOB))), 0) FROM page WHERE chapter_id = ?",
	)
	.bind(id)
	.fetch_one(pool)
	.await?;
	let (original_bytes, blob_bytes, opds_bytes) =
		chapter_disk_breakdown(blobs.to_path_buf(), opds.to_path_buf(), id).await?;
	let breakdown = ChapterCacheBreakdown {
		page_bytes: pages,
		original_bytes,
		blob_bytes,
		opds_bytes,
	};
	let bytes = breakdown.total();
	let _ = sqlx::query("INSERT INTO chapter_cache_state(chapter_id, bytes, page_bytes, original_bytes, blob_bytes, opds_bytes, accessed_at) VALUES (?, ?, ?, ?, ?, ?, ?) ON CONFLICT(chapter_id) DO UPDATE SET bytes=excluded.bytes, page_bytes=excluded.page_bytes, original_bytes=excluded.original_bytes, blob_bytes=excluded.blob_bytes, opds_bytes=excluded.opds_bytes")
		.bind(id).bind(bytes).bind(breakdown.page_bytes).bind(breakdown.original_bytes).bind(breakdown.blob_bytes).bind(breakdown.opds_bytes).bind(unix_now()).execute_write(pool).await?;
	Ok(())
}

pub async fn reconcile_chapter_accounted(state: &std::sync::Arc<crate::state::AppState>, id: i64) -> ApiResult<()> {
	let lock = state.chapter_accounting_lock(id).await;
	let _guard = lock.lock().await;
	reconcile_chapter(&state.pool, &state.config.page_blobs_dir(), &state.config.opds_cbz_dir(), id).await
}

type SourceStatRow = (i64, String, i64, i64, i64, i64, i64, i64);

pub async fn stats(
	pool: &SqlitePool,
	_blobs: &Path,
	_opds: &Path,
	max_bytes: i64,
) -> ApiResult<ChapterCacheStats> {
	let (used, count, last_error): (i64, i64, Option<String>) = sqlx::query_as(
		"SELECT coalesce(sum(bytes),0), coalesce(sum(bytes > 0),0), max(last_error) FROM chapter_cache_state"
	).fetch_one(pool).await?;
	let (page_bytes, original_bytes, blob_bytes, opds_bytes): (i64, i64, i64, i64) = sqlx::query_as(
		"SELECT coalesce(sum(page_bytes),0), coalesce(sum(original_bytes),0), coalesce(sum(blob_bytes),0), coalesce(sum(opds_bytes),0) FROM chapter_cache_state"
	).fetch_one(pool).await?;
	let source_rows: Vec<SourceStatRow> = sqlx::query_as(
		"SELECT m.source_id, s.name, coalesce(sum(st.bytes),0), coalesce(sum(st.bytes > 0),0), \
		 coalesce(sum(st.page_bytes),0), coalesce(sum(st.original_bytes),0), \
		 coalesce(sum(st.blob_bytes),0), coalesce(sum(st.opds_bytes),0) \
		 FROM chapter_cache_state st \
		 JOIN chapter c ON c.id = st.chapter_id \
		 JOIN manga m ON m.id = c.manga_id \
		 JOIN source s ON s.id = m.source_id \
		 GROUP BY m.source_id \
		 HAVING coalesce(sum(st.bytes),0) > 0 \
		 ORDER BY sum(st.bytes) DESC, m.source_id ASC"
	).fetch_all(pool).await?;
	let revision: i64 = sqlx::query_scalar("SELECT revision FROM chapter_cache_meta WHERE id=1")
		.fetch_one(pool)
		.await?;
	Ok(ChapterCacheStats {
		enabled: max_bytes > 0,
		max_bytes: max_bytes.max(MIN_MAX_BYTES),
		used_bytes: used,
		chapter_count: count,
		last_error,
		cache_revision: revision,
		breakdown: ChapterCacheBreakdown {
			page_bytes,
			original_bytes,
			blob_bytes,
			opds_bytes,
		},
		sources: source_rows
			.into_iter()
			.map(
				|(source_id, source_name, used_bytes, chapter_count, pages, originals, blobs, opds)| {
					ChapterCacheSourceStats {
						source_id,
						source_name,
						used_bytes,
						chapter_count,
						breakdown: ChapterCacheBreakdown {
							page_bytes: pages,
							original_bytes: originals,
							blob_bytes: blobs,
							opds_bytes: opds,
						},
					}
				},
			)
			.collect(),
	})
}

/// Lifecycle state of a chapter-cache reconciliation run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ReconcileState {
	/// No run has started yet.
	#[default]
	Idle,
	/// A run is executing or waiting for the cache gate.
	Running,
	/// The last run accounted every chapter.
	Completed,
	/// The last run stopped with an error or without finishing.
	Failed,
	/// The last run was cancelled cooperatively.
	Cancelled,
}

/// Summary of a completed or cancelled reconciliation run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReconcileResult {
	/// Chapters committed by the run.
	pub chapters: u64,
}

/// Serializable snapshot of the chapter-cache reconciliation job.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReconcileStatus {
	/// Current lifecycle state.
	pub status: ReconcileState,
	/// Monotonic run identifier persisted across server restarts: every started run gets a fresh generation.
	pub generation: u64,
	/// Chapters known when the run started.
	pub total: u64,
	/// Chapters processed so far.
	pub processed: u64,
	/// Unix timestamp when the run started.
	pub started_at: Option<i64>,
	/// Unix timestamp when the run finished.
	pub finished_at: Option<i64>,
	/// Wall-clock duration once the run finished.
	pub duration_ms: Option<u64>,
	/// Failure message when the run failed.
	pub error: Option<String>,
	/// Result of a completed or cancelled run.
	pub result: Option<ReconcileResult>,
	/// Whether cancellation was requested for this run.
	pub cancel_requested: bool,
}

/// SSE progress snapshots are emitted at least this many chapters apart so large libraries
/// cannot flood the bounded 1024-event ring; the API status still tracks every batch.
const PROGRESS_EVENT_CHAPTERS: u64 = 1000;

/// Status fan-out buffer; subscribers that fall farther behind receive a `resync` sentinel.
const EVENT_BUFFER: usize = 256;

fn millis_since(started: std::time::Instant) -> u64 {
	u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

struct ReconcileInner {
	status: ReconcileStatus,
	generation: u64,
	started: Option<std::time::Instant>,
	last_progress_event: u64,
}

#[cfg(test)]
type PublishGate = dyn Fn(&ReconcileStatus) + Send + Sync;

/// Coordinates run generations, cancellation and status fan-out for cache reconciliation.
pub struct ReconcileJob {
	pool: SqlitePool,
	start_lock: tokio::sync::Mutex<()>,
	inner: std::sync::Mutex<ReconcileInner>,
	events: tokio::sync::broadcast::Sender<ReconcileStatus>,
	cancel: tokio::sync::watch::Sender<(u64, bool)>,
	clock: std::sync::Arc<dyn Fn() -> i64 + Send + Sync>,
	#[cfg(test)]
	publish_gate: std::sync::Mutex<Option<std::sync::Arc<PublishGate>>>,
}

impl ReconcileJob {
	/// Creates a job backed by the database pool and the system clock.
	pub fn new(pool: SqlitePool) -> std::sync::Arc<Self> {
		Self::with_clock(pool, std::sync::Arc::new(unix_now))
	}

	fn with_clock(
		pool: SqlitePool,
		clock: std::sync::Arc<dyn Fn() -> i64 + Send + Sync>,
	) -> std::sync::Arc<Self> {
		let (cancel, _) = tokio::sync::watch::channel((0, false));
		std::sync::Arc::new(Self {
			pool,
			start_lock: tokio::sync::Mutex::new(()),
			inner: std::sync::Mutex::new(ReconcileInner {
				status: ReconcileStatus::default(),
				generation: 0,
				started: None,
				last_progress_event: 0,
			}),
			events: tokio::sync::broadcast::channel(EVENT_BUFFER).0,
			cancel,
			clock,
			#[cfg(test)]
			publish_gate: std::sync::Mutex::new(None),
		})
	}

	fn lock(&self) -> std::sync::MutexGuard<'_, ReconcileInner> {
		self.inner.lock().expect("reconcile state lock poisoned")
	}

	/// Publishes a status snapshot; callers hold the state lock so event order matches transitions.
	fn publish(&self, status: ReconcileStatus) {
		#[cfg(test)]
		{
			let gate = self
				.publish_gate
				.lock()
				.expect("publish gate lock poisoned")
				.clone();
			if let Some(gate) = gate {
				gate(&status);
			}
		}
		let _ = self.events.send(status);
	}

	/// Subscribes to reconciliation status snapshots.
	pub fn subscribe(&self) -> tokio::sync::broadcast::Receiver<ReconcileStatus> {
		self.events.subscribe()
	}

	/// Wakes tasks waiting for the cache gate when the active generation is cancelled.
	pub fn cancel_receiver(&self) -> tokio::sync::watch::Receiver<(u64, bool)> {
		self.cancel.subscribe()
	}

	/// Reports the latest reconciliation snapshot.
	#[must_use]
	pub fn status(&self) -> ReconcileStatus {
		self.lock().status.clone()
	}

	/// Reserves the next generation and marks a run as running unless one is active.
	///
	/// An active run is returned as `Ok(Err(status))`.
	///
	/// # Errors
	/// Returns an API error if the generation cannot be persisted.
	pub async fn try_start(
		self: &std::sync::Arc<Self>,
	) -> ApiResult<Result<ReconcileGuard, ReconcileStatus>> {
		let _start = self.start_lock.lock().await;
		{
			let inner = self.lock();
			if inner.status.status == ReconcileState::Running {
				return Ok(Err(inner.status.clone()));
			}
		}
		let generation = crate::server_state::next_reconcile_generation(&self.pool).await?;
		{
			let mut inner = self.lock();
			if inner.status.status == ReconcileState::Running {
				return Ok(Err(inner.status.clone()));
			}
			inner.generation = generation;
			let status = ReconcileStatus {
				generation,
				status: ReconcileState::Running,
				started_at: Some((self.clock)()),
				..ReconcileStatus::default()
			};
			inner.status = status.clone();
			inner.started = Some(std::time::Instant::now());
			inner.last_progress_event = 0;
			let _ = self.cancel.send_replace((generation, false));
			self.publish(status);
		}
		Ok(Ok(ReconcileGuard {
			job: self.clone(),
			generation,
			lease: None,
			startup: None,
			finished: false,
		}))
	}

	/// Requests cooperative cancellation of the active run.
	pub fn request_cancel(&self) -> ReconcileStatus {
		let changed = {
			let mut inner = self.lock();
			if inner.status.status == ReconcileState::Running && !inner.status.cancel_requested {
				inner.status.cancel_requested = true;
				let status = inner.status.clone();
				let _ = self.cancel.send_replace((inner.generation, true));
				self.publish(status.clone());
				Some(status)
			} else {
				None
			}
		};
		changed.unwrap_or_else(|| self.status())
	}

	fn progress(&self, generation: u64, processed: u64, total: u64) {
		let mut inner = self.lock();
		if inner.generation != generation || inner.status.status != ReconcileState::Running {
			return;
		}
		inner.status.total = total;
		inner.status.processed = processed.min(total);
		if inner.status.processed
			>= inner
				.last_progress_event
				.saturating_add(PROGRESS_EVENT_CHAPTERS)
		{
			inner.last_progress_event = inner.status.processed;
			self.publish(inner.status.clone());
		}
	}

	fn cancelled(&self, generation: u64) -> bool {
		let inner = self.lock();
		inner.generation != generation
			|| inner.status.status != ReconcileState::Running
			|| inner.status.cancel_requested
	}

	fn finish_with(
		&self,
		generation: u64,
		status: ReconcileState,
		error: Option<String>,
		result: Option<ReconcileResult>,
	) {
		let mut inner = self.lock();
		if inner.generation != generation || inner.status.status != ReconcileState::Running {
			return;
		}
		let finished_at = (self.clock)();
		let duration_ms = inner.started.map(millis_since);
		let current = &mut inner.status;
		current.status = status;
		current.finished_at = Some(finished_at);
		current.duration_ms = duration_ms;
		current.error = error;
		current.result = result;
		self.publish(current.clone());
	}
}

/// Ownership of one running reconciliation generation, its gate lease and startup completion.
pub struct ReconcileGuard {
	job: std::sync::Arc<ReconcileJob>,
	generation: u64,
	lease: Option<tokio::sync::OwnedRwLockWriteGuard<()>>,
	startup: Option<std::sync::Arc<crate::state::AppState>>,
	finished: bool,
}

impl ReconcileGuard {
	/// Returns the job owning this run.
	#[must_use]
	pub fn job(&self) -> std::sync::Arc<ReconcileJob> {
		self.job.clone()
	}

	/// Returns this run's persisted generation number.
	#[must_use]
	pub fn generation(&self) -> u64 {
		self.generation
	}

	/// Attaches the global cache write lease; the pass holds it only while it removes stale files.
	pub fn hold_lease(&mut self, lease: tokio::sync::OwnedRwLockWriteGuard<()>) {
		self.lease = Some(lease);
	}

	/// Marks this run as startup reconciliation and releases startup waiters on drop.
	pub fn mark_startup(&mut self, state: std::sync::Arc<crate::state::AppState>) {
		self.startup = Some(state);
	}

	/// Publishes the completed terminal status for this generation.
	pub fn finish_completed(&mut self, chapters: u64) {
		self.job.finish_with(
			self.generation,
			ReconcileState::Completed,
			None,
			Some(ReconcileResult { chapters }),
		);
		self.finished = true;
	}

	/// Publishes the cancelled terminal status for this generation.
	pub fn finish_cancelled(&mut self, chapters: u64) {
		self.job.finish_with(
			self.generation,
			ReconcileState::Cancelled,
			None,
			Some(ReconcileResult { chapters }),
		);
		self.finished = true;
	}

	/// Publishes the failed terminal status for this generation.
	pub fn finish_failed(&mut self, error: String) {
		self.job
			.finish_with(self.generation, ReconcileState::Failed, Some(error), None);
		self.finished = true;
	}
}

impl Drop for ReconcileGuard {
	fn drop(&mut self) {
		if !self.finished {
			self.job.finish_with(
				self.generation,
				ReconcileState::Failed,
				Some("chapter cache reconciliation task stopped unexpectedly".into()),
				None,
			);
		}
		drop(self.lease.take());
		if let Some(state) = self.startup.take() {
			state.complete_startup_reconcile();
		}
	}
}

/// Outcome of a controlled reconciliation pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReconcileOutcome {
	/// Every chapter was processed.
	Completed { chapters: u64 },
	/// Cancellation stopped the pass after committing some chapters.
	Cancelled { chapters: u64 },
}

/// Startup reconciliation charges historical page rows, blob trees and OPDS archives, then
/// removes cache files whose chapter row no longer exists without following symlinks.
///
/// # Errors
/// Returns an API error when the filesystem scan or a batch fails.
pub async fn reconcile_all(pool: &SqlitePool, blobs: &Path, opds: &Path) -> ApiResult<()> {
	match reconcile_all_controlled(pool, blobs, opds, |_, _| {}, || false).await? {
		ReconcileOutcome::Completed { .. } | ReconcileOutcome::Cancelled { .. } => Ok(()),
	}
}

/// Cancellation is cooperative between batches: rows already committed stay accounted, and the
/// remaining chapters are left for the next run.
///
/// # Errors
/// Returns an API error when the filesystem scan or a batch fails.
pub async fn reconcile_all_controlled<F, C>(
	pool: &SqlitePool,
	blobs: &Path,
	opds: &Path,
	mut on_progress: F,
	is_cancelled: C,
) -> ApiResult<ReconcileOutcome>
where
	F: FnMut(u64, u64) + Send,
	C: Fn() -> bool + Send + Sync + 'static,
{
	run_pass(pool, blobs, opds, &mut on_progress, std::sync::Arc::new(is_cancelled), None).await
}

/// A pass over a serving instance: exclusive only during the stale file cleanup, then each batch
/// takes the leases of its own chapters.
struct LivePass {
	state: std::sync::Arc<crate::state::AppState>,
	cleanup_lease: Option<tokio::sync::OwnedRwLockWriteGuard<()>>,
}

struct BatchLeases<'a> {
	_accounting: Vec<tokio::sync::OwnedMutexGuard<()>>,
	_chapters: Vec<tokio::sync::OwnedRwLockReadGuard<()>>,
	_gate: tokio::sync::RwLockReadGuard<'a, ()>,
}

impl LivePass {
	/// Same order as every other cache user: gate, chapter, accounting.
	async fn lease_batch(&self, ids: &[i64]) -> BatchLeases<'_> {
		let gate = self.state.chapter_cache_gate.read().await;
		let mut chapters = Vec::with_capacity(ids.len());
		for id in ids {
			chapters.push(self.state.chapter_cache_lock(*id).await.read_owned().await);
		}
		let mut accounting = Vec::with_capacity(ids.len());
		for id in ids {
			accounting.push(self.state.chapter_accounting_lock(*id).await.lock_owned().await);
		}
		BatchLeases { _accounting: accounting, _chapters: chapters, _gate: gate }
	}
}

async fn run_pass(
	pool: &SqlitePool,
	blobs: &Path,
	opds: &Path,
	on_progress: &mut (dyn FnMut(u64, u64) + Send),
	is_cancelled: std::sync::Arc<CancelCheck>,
	live: Option<LivePass>,
) -> ApiResult<ReconcileOutcome> {
	let started = std::time::Instant::now();
	let ids: Vec<i64> = sqlx::query_scalar("SELECT id FROM chapter ORDER BY id")
		.fetch_all(pool)
		.await?;
	let total = ids.len();
	tracing::info!(chapters = total, "chapter cache reconciliation started");
	on_progress(0, total as u64);
	let result = reconcile_known_chapters(
		pool,
		blobs,
		opds,
		ids,
		on_progress,
		&is_cancelled,
		live,
	)
	.await;
	let elapsed_ms = millis_since(started);
	match result {
		Ok(ReconcileOutcome::Completed { chapters }) => {
			tracing::info!(chapters = total, elapsed_ms, "chapter cache reconciliation finished");
			Ok(ReconcileOutcome::Completed { chapters })
		}
		Ok(ReconcileOutcome::Cancelled { chapters }) => {
			tracing::info!(
				chapters,
				total,
				elapsed_ms,
				"chapter cache reconciliation cancelled"
			);
			Ok(ReconcileOutcome::Cancelled { chapters })
		}
		Err(error) => {
			tracing::warn!(
				chapters = total,
				elapsed_ms,
				error = %error.message(),
				"chapter cache reconciliation failed"
			);
			Err(error)
		}
	}
}

async fn reconcile_known_chapters(
	pool: &SqlitePool,
	blobs: &Path,
	opds: &Path,
	ids: Vec<i64>,
	on_progress: &mut (dyn FnMut(u64, u64) + Send),
	is_cancelled: &std::sync::Arc<CancelCheck>,
	mut live: Option<LivePass>,
) -> ApiResult<ReconcileOutcome> {
	let started = std::time::Instant::now();
	// Rows per write transaction: bounds lock hold while amortizing commit overhead.
	const BATCH_SIZE: usize = 250;
	// Chapters between info logs and progress snapshots; matches the SSE throttle.
	const PROGRESS_ROWS: usize = 1000;
	let total = ids.len();
	if is_cancelled() {
		return Ok(ReconcileOutcome::Cancelled { chapters: 0 });
	}
	let known = ids.iter().copied().collect::<std::collections::HashSet<i64>>();
	let blobs_path = blobs.to_path_buf();
	let opds_path = opds.to_path_buf();
	let orphan_blobs = blobs_path.clone();
	let orphan_opds = opds_path.clone();
	let orphan_known = known.clone();
	let orphan_cancelled = is_cancelled.clone();
	tokio::task::spawn_blocking(move || {
		remove_orphans(&orphan_blobs, &orphan_opds, &orphan_known, orphan_cancelled.as_ref())
	})
	.await
	.map_err(|error| {
		crate::error::ApiError::internal(format!(
			"chapter cache reconciliation failed: {error}"
		))
	})?
	.map_err(|error| {
		crate::error::ApiError::internal(format!(
			"chapter cache reconciliation failed: {error}"
		))
	})?;
	if is_cancelled() {
		return Ok(ReconcileOutcome::Cancelled { chapters: 0 });
	}
	let staging_root = blobs_path.clone();
	let staging_cancelled = is_cancelled.clone();
	tokio::task::spawn_blocking(move || {
		remove_nested_staging(&staging_root, staging_cancelled.as_ref())
	})
	.await
	.map_err(|error| crate::error::ApiError::internal(format!("chapter cache staging cleanup failed: {error}")))?
	.map_err(|error| crate::error::ApiError::internal(format!("chapter cache staging cleanup failed: {error}")))?;
	if is_cancelled() {
		return Ok(ReconcileOutcome::Cancelled { chapters: 0 });
	}
	if let Some(live) = &mut live {
		live.cleanup_lease = None;
	}
	let mut failures = Vec::new();
	let mut processed = 0usize;
	let mut next_progress = PROGRESS_ROWS;
	for batch in ids.chunks(BATCH_SIZE) {
		if is_cancelled() {
			return if failures.is_empty() {
				Ok(ReconcileOutcome::Cancelled {
					chapters: processed as u64,
				})
			} else {
				Err(reconcile_failures_error(&failures))
			};
		}
		{
			let _leases = match &live {
				Some(live) => Some(live.lease_batch(batch).await),
				None => None,
			};
			let rows = measure_batch(pool, &blobs_path, &opds_path, batch, is_cancelled).await?;
			// A cancelled scan is incomplete; the loop head reports the cancellation.
			if is_cancelled() {
				continue;
			}
			failures.extend(upsert_chunk_with_fallback(pool, &rows).await);
		}
		processed += batch.len();
		on_progress(processed as u64, total as u64);
		if processed >= next_progress || processed == total {
			tracing::info!(
				processed,
				total,
				elapsed_ms = millis_since(started),
				"chapter cache reconciliation progress"
			);
			while next_progress <= processed {
				next_progress += PROGRESS_ROWS;
			}
		}
		tokio::task::yield_now().await;
	}
	if is_cancelled() {
		return if failures.is_empty() {
			Ok(ReconcileOutcome::Cancelled {
				chapters: processed as u64,
			})
		} else {
			Err(reconcile_failures_error(&failures))
		};
	}
	if failures.is_empty() {
		return Ok(ReconcileOutcome::Completed {
			chapters: total as u64,
		});
	}
	Err(reconcile_failures_error(&failures))
}

/// Sizes of one batch; `ids` are sorted.
async fn measure_batch(
	pool: &SqlitePool,
	blobs: &Path,
	opds: &Path,
	ids: &[i64],
	is_cancelled: &std::sync::Arc<CancelCheck>,
) -> ApiResult<Vec<ReconcileRow>> {
	let (Some(first), Some(last)) = (ids.first(), ids.last()) else {
		return Ok(Vec::new());
	};
	let page_rows: Vec<(i64, i64)> = sqlx::query_as(
		"SELECT chapter_id, coalesce(sum(length(CAST(content AS BLOB))), 0) FROM page WHERE chapter_id BETWEEN ? AND ? GROUP BY chapter_id",
	)
	.bind(first)
	.bind(last)
	.fetch_all(pool)
	.await?;
	let page_bytes: std::collections::HashMap<i64, i64> = page_rows.into_iter().collect();
	let (blobs, opds, disk_ids) = (blobs.to_path_buf(), opds.to_path_buf(), ids.to_vec());
	let disk_cancelled = is_cancelled.clone();
	let disk = tokio::task::spawn_blocking(move || {
		reconcile_disk_breakdowns(&blobs, &opds, &disk_ids, disk_cancelled.as_ref())
	})
	.await
	.map_err(|error| crate::error::ApiError::internal(format!("chapter cache reconciliation failed: {error}")))?
	.map_err(|error| crate::error::ApiError::internal(format!("chapter cache reconciliation failed: {error}")))?;
	Ok(ids
		.iter()
		.map(|id| {
			let (original_bytes, blob_bytes, opds_bytes) = disk.get(id).copied().unwrap_or_default();
			let breakdown = ChapterCacheBreakdown {
				page_bytes: page_bytes.get(id).copied().unwrap_or(0),
				original_bytes,
				blob_bytes,
				opds_bytes,
			};
			ReconcileRow { chapter_id: *id, bytes: breakdown.total(), breakdown }
		})
		.collect())
}

fn reconcile_failures_error(failures: &[(i64, String)]) -> crate::error::ApiError {
	let sample = failures
		.iter()
		.take(5)
		.map(|(chapter_id, error)| format!("chapter {chapter_id}: {error}"))
		.collect::<Vec<_>>()
		.join("; ");
	crate::error::ApiError::internal(format!(
		"chapter cache reconciliation failed for {} chapter(s): {sample}",
		failures.len()
	))
}

/// Runs the reconciliation pass for a reserved guard and publishes its terminal status.
pub async fn run_reconcile(state: std::sync::Arc<crate::state::AppState>, mut guard: ReconcileGuard) {
	let job = guard.job();
	let generation = guard.generation();
	let blobs = state.config.page_blobs_dir();
	let opds = state.config.opds_cbz_dir();
	let live = LivePass { state: state.clone(), cleanup_lease: guard.lease.take() };
	let mut on_progress = {
		let job = job.clone();
		move |processed, total| job.progress(generation, processed, total)
	};
	let is_cancelled = std::sync::Arc::new(move || job.cancelled(generation));
	let outcome = run_pass(&state.pool, &blobs, &opds, &mut on_progress, is_cancelled, Some(live)).await;
	match outcome {
		Ok(ReconcileOutcome::Completed { chapters }) => guard.finish_completed(chapters),
		Ok(ReconcileOutcome::Cancelled { chapters }) => guard.finish_cancelled(chapters),
		Err(error) => guard.finish_failed(error.message().to_string()),
	}
}

/// Starts a background reconciliation run unless one is already active.
///
/// # Errors
/// Returns an API error if the run generation cannot be persisted.
pub async fn trigger_reconcile(
	state: &std::sync::Arc<crate::state::AppState>,
) -> ApiResult<ReconcileStatus> {
	let guard = match state.reconcile.try_start().await? {
		Ok(guard) => guard,
		Err(status) => return Ok(status),
	};
	let status = state.reconcile.status();
	let job = state.reconcile.clone();
	let generation = guard.generation();
	let mut cancel = job.cancel_receiver();
	let task_state = state.clone();
	tokio::spawn(async move {
		let mut guard = guard;
		loop {
			if job.cancelled(generation) {
				guard.finish_cancelled(0);
				return;
			}
			let gate = task_state.chapter_cache_gate.clone().write_owned();
			tokio::pin!(gate);
			tokio::select! {
				lease = &mut gate => {
					if job.cancelled(generation) {
						drop(lease);
						guard.finish_cancelled(0);
						return;
					}
					guard.hold_lease(lease);
					break;
				}
				changed = cancel.changed() => {
					if changed.is_err() || job.cancelled(generation) {
						guard.finish_cancelled(0);
						return;
					}
				}
			}
		}
		run_reconcile(task_state, guard).await;
	});
	Ok(status)
}

struct ReconcileRow {
	chapter_id: i64,
	bytes: i64,
	breakdown: ChapterCacheBreakdown,
}

fn is_foreign_key_violation(error: &sqlx::Error) -> bool {
	matches!(error, sqlx::Error::Database(db) if db.is_foreign_key_violation())
}

/// `accessed_at` is bound at upsert time so a long scan does not stamp every row with the
/// timestamp taken when the chapter snapshot was read.
async fn upsert_reconcile_row(
	conn: &mut sqlx::SqliteConnection,
	row: &ReconcileRow,
) -> Result<(), sqlx::Error> {
	sqlx::query("INSERT INTO chapter_cache_state(chapter_id, bytes, page_bytes, original_bytes, blob_bytes, opds_bytes, accessed_at) VALUES (?, ?, ?, ?, ?, ?, ?) ON CONFLICT(chapter_id) DO UPDATE SET bytes=excluded.bytes, page_bytes=excluded.page_bytes, original_bytes=excluded.original_bytes, blob_bytes=excluded.blob_bytes, opds_bytes=excluded.opds_bytes")
		.bind(row.chapter_id)
		.bind(row.bytes)
		.bind(row.breakdown.page_bytes)
		.bind(row.breakdown.original_bytes)
		.bind(row.breakdown.blob_bytes)
		.bind(row.breakdown.opds_bytes)
		.bind(unix_now())
		.execute(conn)
		.await?;
	Ok(())
}

async fn upsert_reconcile_batch(pool: &SqlitePool, rows: &[ReconcileRow]) -> Result<(), sqlx::Error> {
	let mut tx = crate::db::begin_write(pool).await?;
	for row in rows {
		if let Err(error) = upsert_reconcile_row(&mut tx, row).await {
			let _ = tx.rollback().await;
			return Err(error);
		}
	}
	tx.commit().await?;
	Ok(())
}

/// Runs one row inside a savepoint of the shared fallback transaction. The outer error is a
/// savepoint/bookkeeping failure; the inner error is the row's insert failure after cleanup.
async fn upsert_reconcile_row_savepointed(
	tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
	row: &ReconcileRow,
) -> Result<Result<(), sqlx::Error>, sqlx::Error> {
	sqlx::query("SAVEPOINT reconcile_row")
		.execute(&mut **tx)
		.await?;
	match upsert_reconcile_row(tx, row).await {
		Ok(()) => {
			sqlx::query("RELEASE SAVEPOINT reconcile_row")
				.execute(&mut **tx)
				.await?;
			Ok(Ok(()))
		}
		Err(error) => {
			sqlx::query("ROLLBACK TO SAVEPOINT reconcile_row")
				.execute(&mut **tx)
				.await?;
			sqlx::query("RELEASE SAVEPOINT reconcile_row")
				.execute(&mut **tx)
				.await?;
			Ok(Err(error))
		}
	}
}

/// Retries a failed batch in ONE write transaction with a savepoint per row so a chapter
/// deleted after the snapshot (or one bad row) cannot discard the remaining row accounting
/// and cannot turn into one commit per row.
async fn upsert_chunk_fallback_savepointed(
	pool: &SqlitePool,
	rows: &[ReconcileRow],
) -> Vec<(i64, String)> {
	let mut tx = match crate::db::begin_write(pool).await {
		Ok(tx) => tx,
		Err(error) => {
			return rows
				.iter()
				.map(|row| (row.chapter_id, error.to_string()))
				.collect();
		}
	};
	let mut failures = Vec::new();
	for row in rows {
		match upsert_reconcile_row_savepointed(&mut tx, row).await {
			Ok(Ok(())) => {}
			Ok(Err(error)) if is_foreign_key_violation(&error) => {
				tracing::info!(
					chapter_id = row.chapter_id,
					"skipping chapter removed during cache reconciliation"
				);
			}
			Ok(Err(error)) => {
				tracing::warn!(
					chapter_id = row.chapter_id,
					error = %error,
					"chapter cache reconciliation row failed"
				);
				failures.push((row.chapter_id, error.to_string()));
			}
			Err(error) => {
				tracing::warn!(
					rows = rows.len(),
					error = %error,
					"chapter cache reconciliation fallback transaction failed"
				);
				let _ = tx.rollback().await;
				return rows
					.iter()
					.map(|row| (row.chapter_id, error.to_string()))
					.collect();
			}
		}
	}
	if let Err(error) = tx.commit().await {
		tracing::warn!(
			rows = rows.len(),
			error = %error,
			"chapter cache reconciliation batch commit failed"
		);
		return rows
			.iter()
			.map(|row| (row.chapter_id, error.to_string()))
			.collect();
	}
	failures
}

/// One failed batch retries in one savepointed transaction so a chapter deleted after the
/// snapshot (or one bad row) cannot discard the remaining chapters' accounting.
async fn upsert_chunk_with_fallback(
	pool: &SqlitePool,
	rows: &[ReconcileRow],
) -> Vec<(i64, String)> {
	if rows.is_empty() {
		return Vec::new();
	}
	match upsert_reconcile_batch(pool, rows).await {
		Ok(()) => Vec::new(),
		Err(error) => {
			tracing::warn!(
				rows = rows.len(),
				error = %error,
				"chapter cache reconciliation batch failed; retrying rows in one transaction"
			);
			upsert_chunk_fallback_savepointed(pool, rows).await
		}
	}
}

/// Canonical `<root>/<id>` entries for known chapters. A symlinked, missing or non-directory
/// root yields an empty map (all disk bytes count as 0), and symlinked entries are skipped.
fn canonical_chapter_paths(
	root: &Path,
	known: &std::collections::HashSet<i64>,
	is_cancelled: &CancelCheck,
) -> std::io::Result<std::collections::HashMap<i64, std::path::PathBuf>> {
	let mut paths = std::collections::HashMap::new();
	match std::fs::symlink_metadata(root) {
		Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => return Ok(paths),
		Ok(_) => {}
		Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(paths),
		Err(error) => return Err(error),
	}
	let entries = match std::fs::read_dir(root) {
		Ok(entries) => entries,
		Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(paths),
		Err(error) => return Err(error),
	};
	for entry in entries {
		if is_cancelled() {
			break;
		}
		let entry = entry?;
		let file_name = entry.file_name();
		let Some(name) = file_name.to_str() else {
			continue;
		};
		let Ok(id) = name.parse::<i64>() else {
			continue;
		};
		if name != id.to_string() || !known.contains(&id) {
			continue;
		}
		paths.insert(id, entry.path());
	}
	Ok(paths)
}

fn is_real_dir(path: &Path) -> std::io::Result<bool> {
	match std::fs::symlink_metadata(path) {
		Ok(meta) => Ok(!meta.file_type().is_symlink() && meta.is_dir()),
		Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
		Err(error) => Err(error),
	}
}

fn opds_archive_bytes(path: &Path, is_cancelled: &CancelCheck) -> std::io::Result<i64> {
	match std::fs::symlink_metadata(path) {
		Ok(meta) if meta.file_type().is_symlink() => Ok(0),
		Ok(meta) if meta.is_dir() => tree_bytes_cancellable(path, is_cancelled),
		Ok(meta) => Ok(i64::try_from(meta.len()).unwrap_or(i64::MAX)),
		Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(0),
		Err(error) => Err(error),
	}
}

/// One filesystem pass over canonical `<root>/<id>` entries. Intentional differences from the
/// per-chapter `reconcile_chapter` helper: a symlinked root counts as 0 (the per-chapter path
/// traverses through it); a regular file at `blobs/<id>` counts as 0 without error (the
/// per-chapter scan probes `<file>/originals` and may surface a filesystem error); originals
/// are only inspected inside a real (non-symlink) chapter directory, so a symlinked chapter
/// directory's target originals subtree is never traversed.
fn reconcile_disk_breakdowns(
	blobs: &Path,
	opds: &Path,
	ids: &[i64],
	is_cancelled: &CancelCheck,
) -> std::io::Result<std::collections::HashMap<i64, (i64, i64, i64)>> {
	let known = ids.iter().copied().collect::<std::collections::HashSet<i64>>();
	let blob_paths = canonical_chapter_paths(blobs, &known, is_cancelled)?;
	if is_cancelled() {
		return Ok(std::collections::HashMap::new());
	}
	let opds_paths = canonical_chapter_paths(opds, &known, is_cancelled)?;
	if is_cancelled() {
		return Ok(std::collections::HashMap::new());
	}
	let mut breakdowns = std::collections::HashMap::with_capacity(ids.len());
	for id in ids {
		if is_cancelled() {
			break;
		}
		let (original_bytes, blob_bytes) = match blob_paths.get(id) {
			Some(path) if is_real_dir(path)? => {
				let blob_total = tree_bytes_cancellable(path, is_cancelled)?;
				let originals = path.join("originals");
				let original_bytes = if is_real_dir(&originals)? {
					tree_bytes_cancellable(&originals, is_cancelled)?
				} else {
					0
				};
				(original_bytes, blob_total.saturating_sub(original_bytes))
			}
			_ => (0, 0),
		};
		let opds_bytes = match opds_paths.get(id) {
			Some(path) => opds_archive_bytes(path, is_cancelled)?,
			None => 0,
		};
		breakdowns.insert(*id, (original_bytes, blob_bytes, opds_bytes));
	}
	Ok(breakdowns)
}

fn remove_orphans(
	blobs: &Path,
	opds: &Path,
	known: &std::collections::HashSet<i64>,
	is_cancelled: &CancelCheck,
) -> std::io::Result<()> {
	for root in [blobs, opds] {
		if is_cancelled() {
			return Ok(());
		}
		if !is_real_dir(root)? {
			continue;
		}
		for entry in std::fs::read_dir(root)? {
			if is_cancelled() {
				return Ok(());
			}
			let item = entry?;
			let Some(name) = item.file_name().to_str().map(str::to_string) else {
				continue;
			};
			if let Some(id) = name
				.strip_suffix(".previous")
				.and_then(|s| s.parse::<i64>().ok())
			{
				let previous = item.path();
				let canonical = root.join(id.to_string());
				let kind = item.file_type()?;
				if kind.is_symlink() || !known.contains(&id) {
					remove_path_sync(&previous)?;
				} else if !canonical.exists() {
					std::fs::rename(previous, canonical)?;
				} else {
					remove_path_sync(&previous)?;
				}
			}
		}
		if is_cancelled() {
			return Ok(());
		}
		for entry in std::fs::read_dir(root)? {
			if is_cancelled() {
				return Ok(());
			}
			let item = entry?;
			let kind = item.file_type()?;
			if kind.is_symlink() {
				continue;
			}
			if item.file_name().to_string_lossy().ends_with(".previous") {
				continue;
			}
			if item.file_name().to_string_lossy().ends_with(".staging") {
				remove_path_sync(&item.path())?;
				continue;
			}
			let Some(id) = item
				.file_name()
				.to_str()
				.and_then(|name| name.parse::<i64>().ok())
			else {
				if kind.is_dir() {
					std::fs::remove_dir_all(item.path())?;
				} else {
					std::fs::remove_file(item.path())?;
				}
				continue;
			};
			if !known.contains(&id) {
				if kind.is_dir() {
					std::fs::remove_dir_all(item.path())?;
				} else {
					std::fs::remove_file(item.path())?;
				}
			}
		}
	}
	Ok(())
}

fn remove_nested_staging(path: &Path, is_cancelled: &CancelCheck) -> std::io::Result<()> {
	if is_cancelled() {
		return Ok(());
	}
	let meta = match std::fs::symlink_metadata(path) {
		Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => return Ok(()),
		Ok(meta) => meta,
		Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
		Err(error) => return Err(error),
	};
	let _ = meta;
	for entry in std::fs::read_dir(path)? {
		if is_cancelled() {
			return Ok(());
		}
		let entry = entry?;
		let kind = entry.file_type()?;
		if kind.is_symlink() { continue; }
		let child = entry.path();
		if kind.is_dir() && entry.file_name().to_string_lossy().ends_with(".staging") {
			std::fs::remove_dir_all(child)?;
		} else if kind.is_dir() {
			remove_nested_staging(&child, is_cancelled)?;
		}
	}
	Ok(())
}

fn remove_path_sync(path: &Path) -> std::io::Result<()> {
	match std::fs::symlink_metadata(path) {
		Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => std::fs::remove_file(path),
		Ok(_) => std::fs::remove_dir_all(path),
		Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
		Err(error) => Err(error),
	}
}

async fn remove_path_async(path: &Path) -> std::io::Result<()> {
	match tokio::fs::symlink_metadata(path).await {
		Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
			tokio::fs::remove_file(path).await
		}
		Ok(_) => tokio::fs::remove_dir_all(path).await,
		Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
		Err(error) => Err(error),
	}
}

pub async fn clear(pool: &SqlitePool, blobs: &Path, opds: &Path) -> ApiResult<(i64, i64, i64)> {
	let ids: Vec<i64> = sqlx::query_scalar(
		"SELECT id FROM chapter WHERE pages_analyzed_at IS NOT NULL
		 UNION SELECT chapter_id FROM chapter_cache_state
		 UNION SELECT chapter_id FROM page",
	)
	.fetch_all(pool)
	.await?;
	clear_inner(pool, blobs, opds, None, ids).await
}

/// Scoped variant of [`clear`]: only chapters belonging to one source. Download products
/// are untouched here the same as in the global clear.
pub async fn clear_for_source(
	pool: &SqlitePool,
	blobs: &Path,
	opds: &Path,
	source_id: i64,
) -> ApiResult<(i64, i64, i64)> {
	let ids: Vec<i64> = sqlx::query_scalar(
		"SELECT id FROM chapter WHERE manga_id IN (SELECT id FROM manga WHERE source_id = ?)
		 AND (pages_analyzed_at IS NOT NULL
		 OR id IN (SELECT chapter_id FROM chapter_cache_state)
		 OR id IN (SELECT chapter_id FROM page))",
	)
	.bind(source_id)
	.fetch_all(pool)
	.await?;
	clear_inner(pool, blobs, opds, None, ids).await
}

async fn clear_inner(
	pool: &SqlitePool,
	blobs: &Path,
	opds: &Path,
	fail_on: Option<&Path>,
	ids: Vec<i64>,
) -> ApiResult<(i64, i64, i64)> {
	let current = stats(pool, blobs, opds, DEFAULT_MAX_BYTES).await?;
	let mut failures = Vec::<(i64, String)>::new();
	for id in &ids {
		for suffix in ["", ".previous", ".staging"] {
			for root in [blobs, opds] {
				let path = root.join(format!("{id}{suffix}"));
				let removal = if fail_on == Some(path.as_path()) {
					Err(std::io::Error::new(
						std::io::ErrorKind::PermissionDenied,
						"injected removal failure",
					))
				} else {
					remove_path_async(&path).await
				};
				if let Err(error) = removal {
					failures.push((*id, format!("chapter {id} cache path: {error}")));
				}
			}
		}
	}
	let mut tx = crate::db::begin_write(pool).await?;
	let revision = if ids.is_empty() {
		None
	} else {
		Some(
			sqlx::query_scalar::<_, i64>(
				"UPDATE chapter_cache_meta SET revision=revision+1 WHERE id=1 RETURNING revision",
			)
			.fetch_one(&mut **tx)
			.await?,
		)
	};
	for id in &ids {
		sqlx::query("DELETE FROM page WHERE chapter_id = ?")
			.bind(id)
			.execute(&mut **tx)
			.await?;
		crate::store::chapter::clear_analyzed(&mut tx, *id).await?;
		sqlx::query("INSERT INTO chapter_cache_state(chapter_id,bytes,page_bytes,original_bytes,blob_bytes,opds_bytes,accessed_at,revision,last_error) VALUES (?,0,0,0,0,0,?,?,NULL) ON CONFLICT(chapter_id) DO UPDATE SET bytes=0, page_bytes=0, original_bytes=0, blob_bytes=0, opds_bytes=0, revision=excluded.revision, accessed_at=excluded.accessed_at, last_error=NULL")
			.bind(id).bind(unix_now()).bind(revision.unwrap_or(1)).execute(&mut **tx).await?;
	}
	tx.commit().await?;
	for id in &ids {
		reconcile_chapter(pool, blobs, opds, *id).await?;
	}
	if !failures.is_empty() {
		let message = failures
			.iter()
			.map(|(_, error)| error.as_str())
			.collect::<Vec<_>>()
			.join("; ");
		for (id, error) in &failures {
			let _ = sqlx::query("UPDATE chapter_cache_state SET last_error=? WHERE chapter_id=?")
				.bind(error)
				.bind(id)
				.execute_write(pool)
				.await;
		}
		return Err(crate::error::ApiError::internal(format!(
			"chapter cache clear incomplete: {message}"
		)));
	}
	let after = stats(pool, blobs, opds, DEFAULT_MAX_BYTES).await?;
	Ok((
		current.used_bytes.saturating_sub(after.used_bytes),
		after.used_bytes,
		after.chapter_count,
	))
}

pub async fn clear_state(
	state: &std::sync::Arc<crate::state::AppState>,
) -> ApiResult<(i64, i64, i64)> {
	let _lease = state.chapter_cache_gate.write().await;
	clear(
		&state.pool,
		&state.config.page_blobs_dir(),
		&state.config.config_dir.join("opds-cbz"),
	)
	.await
}

/// Scoped clear under the same global write lease: readers never observe a half-cleared chapter.
pub async fn clear_source_state(
	state: &std::sync::Arc<crate::state::AppState>,
	source_id: i64,
) -> ApiResult<(i64, i64, i64)> {
	let _lease = state.chapter_cache_gate.write().await;
	clear_for_source(
		&state.pool,
		&state.config.page_blobs_dir(),
		&state.config.config_dir.join("opds-cbz"),
		source_id,
	)
	.await
}

/// Enforce the configured soft limit oldest-first. The global read lease excludes a manual clear;
/// a per-chapter write lease skips only assets currently used by a reader or download.
pub async fn enforce_limit(state: &std::sync::Arc<crate::state::AppState>) -> ApiResult<()> {
	let (_, max_bytes) = settings(&state.pool).await?;
	enforce_limit_with_budget(state, max_bytes).await
}

async fn enforce_limit_with_budget(
	state: &std::sync::Arc<crate::state::AppState>,
	max_bytes: i64,
) -> ApiResult<()> {
	let Some(_collector) = state.try_chapter_cache_collect() else {
		return Ok(());
	};
	let Ok(_shared) = state.chapter_cache_gate.try_read() else {
		return Ok(());
	};
	let (used,): (i64,) = sqlx::query_as("SELECT coalesce(sum(bytes),0) FROM chapter_cache_state")
		.fetch_one(&state.pool)
		.await?;
	if used <= max_bytes {
		return Ok(());
	}
	let rows: Vec<(i64, i64)> = sqlx::query_as("SELECT chapter_id, bytes FROM chapter_cache_state WHERE bytes > 0 AND accessed_at < ? ORDER BY accessed_at ASC, chapter_id ASC")
		.bind(unix_now() - 300).fetch_all(&state.pool).await?;
	let mut projected = used;
	for (id, _listed_bytes) in rows {
		if projected <= max_bytes {
			break;
		}
		let chapter_lock = state.chapter_cache_lock(id).await;
		let Ok(_chapter) = chapter_lock.try_write() else {
			continue;
		};
		let current: Option<(i64, i64)> =
			sqlx::query_as("SELECT bytes, accessed_at FROM chapter_cache_state WHERE chapter_id=?")
				.bind(id)
				.fetch_optional(&state.pool)
				.await?;
		let Some((current_bytes, accessed_at)) = current else {
			continue;
		};
		if current_bytes <= 0 || accessed_at >= unix_now() - 300 {
			continue;
		}
		let blob_path = state.config.page_blobs_dir().join(id.to_string());
		let opds_path = state
			.config
			.config_dir
			.join("opds-cbz")
			.join(id.to_string());
		let blob_result = remove_path_async(&blob_path).await;
		let opds_result = remove_path_async(&opds_path).await;
		let _ = remove_path_async(&blob_path.with_extension("previous")).await;
		let _ = remove_path_async(&blob_path.with_extension("staging")).await;
		let _ = remove_path_async(&opds_path.with_extension("previous")).await;
		let _ = remove_path_async(&opds_path.with_extension("staging")).await;
		let failure = if blob_result
			.as_ref()
			.is_err_and(|error| error.kind() != std::io::ErrorKind::NotFound)
			|| opds_result
				.as_ref()
				.is_err_and(|error| error.kind() != std::io::ErrorKind::NotFound)
		{
			Some(format!(
				"blob removal: {blob_result:?}; OPDS removal: {opds_result:?}"
			))
		} else {
			None
		};
		let mut tx = crate::db::begin_write(&state.pool).await?;
		let revision: i64 = sqlx::query_scalar(
			"UPDATE chapter_cache_meta SET revision=revision+1 WHERE id=1 RETURNING revision",
		)
		.fetch_one(&mut **tx)
		.await?;
		sqlx::query("DELETE FROM page WHERE chapter_id = ?")
			.bind(id)
			.execute(&mut **tx)
			.await?;
		crate::store::chapter::clear_analyzed(&mut tx, id).await?;
		sqlx::query(
			"UPDATE chapter_cache_state SET bytes=0, page_bytes=0, original_bytes=0, blob_bytes=0, opds_bytes=0, revision=?, last_error=? WHERE chapter_id=?",
		)
		.bind(revision)
		.bind(failure.as_deref())
		.bind(id)
		.execute(&mut **tx)
		.await?;
		tx.commit().await?;
		reconcile_chapter(
			&state.pool,
			&state.config.page_blobs_dir(),
			&state.config.config_dir.join("opds-cbz"),
			id,
		)
		.await?;
		if let Some(failure) = failure {
			let _ = sqlx::query("UPDATE chapter_cache_state SET last_error=? WHERE chapter_id=?")
				.bind(failure)
				.bind(id)
				.execute_write(&state.pool)
				.await?;
		}
		projected = sqlx::query_scalar("SELECT coalesce(sum(bytes),0) FROM chapter_cache_state")
			.fetch_one(&state.pool)
			.await?;
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::sync::Arc;

	async fn app_state(tmp: &tempfile::TempDir) -> std::sync::Arc<crate::state::AppState> {
		let config = crate::config::Config {
			config_dir: tmp.path().to_path_buf(),
			database_url: format!("sqlite://{}/gate.db?mode=rwc", tmp.path().display()),
			downloads_dir: tmp.path().join("downloads"),
			..crate::config::Config::default()
		};
		let pool = crate::db::create_pool(&config.database_url)
			.await
			.expect("pool");
		let (defaults_tx, _) = tokio::sync::mpsc::unbounded_channel();
		let (cookie_tx, _) = tokio::sync::mpsc::unbounded_channel();
		crate::state::AppState::new(pool, config, defaults_tx, cookie_tx)
	}

	async fn cached_chapter(
		state: &crate::state::AppState,
		key: &str,
		bytes: i64,
		accessed_at: i64,
	) -> i64 {
		let source: i64 = sqlx::query_scalar(
			"INSERT INTO source(key,name,wasm_path) VALUES (?, 'Source','') RETURNING id",
		)
		.bind(format!("source-{key}"))
		.fetch_one(&state.pool)
		.await
		.expect("source");
		let manga: i64 =
			sqlx::query_scalar("INSERT INTO manga(source_id,key) VALUES (?, ?) RETURNING id")
				.bind(source)
				.bind(format!("manga-{key}"))
				.fetch_one(&state.pool)
				.await
				.expect("manga");
		let chapter: i64 = sqlx::query_scalar(
			"INSERT INTO chapter(manga_id,key,page_count) VALUES (?, ?,1) RETURNING id",
		)
		.bind(manga)
		.bind(format!("chapter-{key}"))
		.fetch_one(&state.pool)
		.await
		.expect("chapter");
		sqlx::query(
			"INSERT INTO page(chapter_id,idx,content) VALUES (?,0,'{\"content\":\"cached\"}')",
		)
		.bind(chapter)
		.execute(&state.pool)
		.await
		.expect("page");
		sqlx::query("INSERT INTO chapter_cache_state(chapter_id,bytes,accessed_at) VALUES (?,?,?)")
			.bind(chapter)
			.bind(bytes)
			.bind(accessed_at)
			.execute(&state.pool)
			.await
			.expect("cache state");
		let blob = state.config.page_blobs_dir().join(chapter.to_string());
		std::fs::create_dir_all(&blob).expect("blob dir");
		std::fs::write(blob.join("0.png"), vec![b'x'; bytes as usize]).expect("blob");
		chapter
	}

	async fn chapter_without_cache(state: &crate::state::AppState, key: &str) -> i64 {
		let source: i64 = sqlx::query_scalar(
			"INSERT INTO source(key,name,wasm_path) VALUES (?, 'Source','') RETURNING id",
		)
		.bind(format!("source-{key}"))
		.fetch_one(&state.pool)
		.await
		.expect("source");
		let manga: i64 =
			sqlx::query_scalar("INSERT INTO manga(source_id,key) VALUES (?, ?) RETURNING id")
				.bind(source)
				.bind(format!("manga-{key}"))
				.fetch_one(&state.pool)
				.await
				.expect("manga");
		sqlx::query_scalar(
			"INSERT INTO chapter(manga_id,key,page_count) VALUES (?, ?, 1) RETURNING id",
		)
		.bind(manga)
		.bind(format!("chapter-{key}"))
		.fetch_one(&state.pool)
		.await
		.expect("chapter")
	}

	type CacheRow = (i64, i64, i64, i64, i64, i64, i64, Option<String>);

	async fn cache_row(pool: &SqlitePool, chapter_id: i64) -> CacheRow {
		sqlx::query_as(
			"SELECT bytes, page_bytes, original_bytes, blob_bytes, opds_bytes, accessed_at, \
			 revision, last_error FROM chapter_cache_state WHERE chapter_id = ?",
		)
		.bind(chapter_id)
		.fetch_one(pool)
		.await
		.expect("chapter cache state row")
	}

	#[tokio::test]
	async fn breakdown_components_sum_to_total_and_stats_group_by_source() {
		let tmp = tempfile::tempdir().expect("tempdir");
		let state = app_state(&tmp).await;
		let chapter = cached_chapter(&state, "breakdown", 100, unix_now()).await;
		// Originals subtree: counted as original bytes, not blob bytes.
		let originals = state.config.page_blobs_dir().join(chapter.to_string()).join("originals/0");
		std::fs::create_dir_all(&originals).expect("originals dir");
		std::fs::write(originals.join("bytes"), vec![b'o'; 40]).expect("original bytes");
		std::fs::write(originals.join("mime"), b"image/png").expect("original mime");
		let opds = state.config.config_dir.join("opds-cbz");
		std::fs::create_dir_all(&opds).expect("opds dir");
		std::fs::write(opds.join(chapter.to_string()), vec![b'z'; 7]).expect("opds archive");
		reconcile_chapter(&state.pool, &state.config.page_blobs_dir(), &opds, chapter)
			.await
			.expect("reconcile");
		let (bytes, page_bytes, original_bytes, blob_bytes, opds_bytes): (i64, i64, i64, i64, i64) =
			sqlx::query_as("SELECT bytes, page_bytes, original_bytes, blob_bytes, opds_bytes FROM chapter_cache_state WHERE chapter_id=?")
				.bind(chapter)
				.fetch_one(&state.pool)
				.await
				.expect("state row");
		assert_eq!(page_bytes, "{\"content\":\"cached\"}".len() as i64);
		assert_eq!(original_bytes, 40 + "image/png".len() as i64);
		assert_eq!(blob_bytes, 100);
		assert_eq!(opds_bytes, 7);
		assert_eq!(bytes, page_bytes + original_bytes + blob_bytes + opds_bytes);
		let report = stats(&state.pool, &state.config.page_blobs_dir(), &opds, DEFAULT_MAX_BYTES)
			.await
			.expect("stats");
		assert_eq!(report.used_bytes, bytes);
		assert_eq!(report.breakdown.total(), report.used_bytes);
		assert_eq!(report.breakdown.original_bytes, original_bytes);
		assert_eq!(report.sources.len(), 1);
		let source_row = &report.sources[0];
		assert_eq!(source_row.used_bytes, bytes);
		assert_eq!(source_row.chapter_count, 1);
		assert_eq!(source_row.breakdown.blob_bytes, blob_bytes);
	}

	#[tokio::test]
	async fn clear_for_source_only_clears_that_sources_chapters() {
		let tmp = tempfile::tempdir().expect("tempdir");
		let state = app_state(&tmp).await;
		let first = cached_chapter(&state, "first", 100, unix_now()).await;
		let second = cached_chapter(&state, "second", 200, unix_now()).await;
		let blobs = state.config.page_blobs_dir();
		let opds = state.config.config_dir.join("opds-cbz");
		reconcile_chapter(&state.pool, &blobs, &opds, first).await.expect("reconcile first");
		reconcile_chapter(&state.pool, &blobs, &opds, second).await.expect("reconcile second");
		let second_source: i64 = sqlx::query_scalar(
			"SELECT m.source_id FROM manga m JOIN chapter c ON c.manga_id=m.id WHERE c.id=?",
		)
		.bind(second)
		.fetch_one(&state.pool)
		.await
		.expect("second source");
		let (cleared, used_after, _count) =
			clear_for_source(&state.pool, &blobs, &opds, second_source)
				.await
				.expect("scoped clear");
		assert!(cleared > 0, "scoped clear reports freed bytes");
		// The other source's chapter keeps its pages, blob files and accounting.
		assert_eq!(
			sqlx::query_scalar::<_, i64>("SELECT count(*) FROM page WHERE chapter_id=?")
				.bind(first)
				.fetch_one(&state.pool)
				.await
				.expect("first pages"),
			1
		);
		assert!(blobs.join(first.to_string()).join("0.png").exists());
		assert!(!blobs.join(second.to_string()).exists());
		assert_eq!(
			sqlx::query_scalar::<_, i64>("SELECT count(*) FROM page WHERE chapter_id=?")
				.bind(second)
				.fetch_one(&state.pool)
				.await
				.expect("second pages"),
			0
		);
		let remaining: i64 = sqlx::query_scalar(
			"SELECT bytes FROM chapter_cache_state WHERE chapter_id=?",
		)
		.bind(first)
		.fetch_one(&state.pool)
		.await
		.expect("first bytes");
		assert_eq!(used_after, remaining);
		let report = stats(&state.pool, &blobs, &opds, DEFAULT_MAX_BYTES)
			.await
			.expect("stats after");
		assert_eq!(report.sources.len(), 1);
		assert_eq!(report.sources[0].source_id, {
			sqlx::query_scalar::<_, i64>(
				"SELECT m.source_id FROM manga m JOIN chapter c ON c.manga_id=m.id WHERE c.id=?",
			)
			.bind(first)
			.fetch_one(&state.pool)
			.await
			.expect("first source")
		});
	}

	#[tokio::test]
	async fn overlapping_download_miss_and_reader_share_fetch_and_reader_persists_it() {
		use std::sync::atomic::{AtomicUsize, Ordering};
		let tmp = tempfile::tempdir().expect("tempdir");
		let state = app_state(&tmp).await;
		let chapter = cached_chapter(&state, "flight", 0, unix_now()).await;
		let source: i64 = sqlx::query_scalar("SELECT m.source_id FROM manga m JOIN chapter c ON c.manga_id=m.id WHERE c.id=?")
			.bind(chapter).fetch_one(&state.pool).await.expect("source id");
		let content = serde_json::json!({"Url": ["http://fixture.invalid/page.jpg", null]});
		let count = Arc::new(AtomicUsize::new(0));
		let started = Arc::new(tokio::sync::Notify::new());
		let release = Arc::new(tokio::sync::Notify::new());
		let download_state = state.clone();
		let download_count = count.clone();
		let download_started = started.clone();
		let download_release = release.clone();
		let download_content = content.clone();
		let download = tokio::spawn(async move {
			page_original(&download_state, chapter, 0, source, &download_content, false, async move {
				download_count.fetch_add(1, Ordering::SeqCst);
				download_started.notify_one();
				download_release.notified().await;
				Ok((b"upstream-image".to_vec(), "image/jpeg".to_string()))
			}).await
		});
		started.notified().await;
		let flight = state.chapter_original_lock(chapter, 0).await;
		let reader_state = state.clone();
		let reader_count = count.clone();
		let reader_content = content.clone();
		let reader = tokio::spawn(async move {
			page_original(&reader_state, chapter, 0, source, &reader_content, true, async move {
				reader_count.fetch_add(1, Ordering::SeqCst);
				Ok((b"unexpected-refetch".to_vec(), "image/jpeg".to_string()))
			}).await
		});
		while Arc::strong_count(&flight) < 3 { tokio::task::yield_now().await; }
		drop(flight);
		release.notify_one();
		assert_eq!(download.await.expect("download task").expect("download bytes").0, b"upstream-image");
		assert_eq!(reader.await.expect("reader task").expect("reader bytes").0, b"upstream-image");
		assert_eq!(count.load(Ordering::SeqCst), 1);
		assert_eq!(read_page_original(&state, chapter, 0, source, &content).await.expect("reader persisted original"), (b"upstream-image".to_vec(), "image/jpeg".to_string()));
	}

	#[tokio::test]
	async fn corrupt_original_is_a_miss_and_write_failure_still_serves_fetched_bytes() {
		use std::sync::atomic::{AtomicUsize, Ordering};
		let tmp = tempfile::tempdir().expect("tempdir");
		let state = app_state(&tmp).await;
		let chapter = cached_chapter(&state, "integrity", 0, unix_now()).await;
		let source: i64 = sqlx::query_scalar("SELECT m.source_id FROM manga m JOIN chapter c ON c.manga_id=m.id WHERE c.id=?")
			.bind(chapter).fetch_one(&state.pool).await.expect("source id");
		let content = serde_json::json!({"Zip": ["http://fixture.invalid/book.cbz", "page.png"]});
		crate::cache::reconcile_chapter(&state.pool, &state.config.page_blobs_dir(), &state.config.opds_cbz_dir(), chapter).await.expect("initial accounting");
		page_original(&state, chapter, 0, source, &content, true, async { Ok((b"original".to_vec(), "image/png".to_string())) }).await.expect("cache original");
		let original_dir = state.config.page_blobs_dir().join(chapter.to_string()).join("originals/0");
		std::fs::write(original_dir.join("bytes"), b"corrupt").expect("corrupt bytes");
		assert!(read_page_original(&state, chapter, 0, source, &content).await.is_none());
		let count = Arc::new(AtomicUsize::new(0));
		let fetch_count = count.clone();
		let repaired = page_original(&state, chapter, 0, source, &content, true, async move {
			fetch_count.fetch_add(1, Ordering::SeqCst);
			Ok((b"repaired".to_vec(), "image/png".to_string()))
		}).await.expect("repair serves bytes");
		assert_eq!(repaired.0, b"repaired");
		assert_eq!(count.load(Ordering::SeqCst), 1);
		assert_eq!(read_page_original(&state, chapter, 0, source, &content).await.expect("valid replacement").0, b"repaired");
		let page_bytes: i64 = sqlx::query_scalar("SELECT coalesce(sum(length(CAST(content AS BLOB))),0) FROM page WHERE chapter_id=?")
			.bind(chapter).fetch_one(&state.pool).await.expect("page bytes");
		let disk_bytes = chapter_disk_bytes_blocking(&state.config.page_blobs_dir(), &state.config.opds_cbz_dir(), chapter).expect("disk bytes");
		let accounted: i64 = sqlx::query_scalar("SELECT bytes FROM chapter_cache_state WHERE chapter_id=?")
			.bind(chapter).fetch_one(&state.pool).await.expect("accounted bytes");
		assert_eq!(accounted, page_bytes + disk_bytes, "corrupt-entry repair reconciles actual bytes without double charging");

		let blocked_chapter = cached_chapter(&state, "write-failure", 0, unix_now()).await;
		let blocked_source: i64 = sqlx::query_scalar("SELECT m.source_id FROM manga m JOIN chapter c ON c.manga_id=m.id WHERE c.id=?")
			.bind(blocked_chapter).fetch_one(&state.pool).await.expect("source id");
		let blocked_content = serde_json::json!({"Url": ["http://fixture.invalid/blocked.png", null]});
		let chapter_dir = state.config.page_blobs_dir().join(blocked_chapter.to_string());
		std::fs::create_dir_all(&chapter_dir).expect("chapter dir");
		std::fs::write(chapter_dir.join("originals"), b"not a directory").expect("block originals dir");
		let served = page_original(&state, blocked_chapter, 0, blocked_source, &blocked_content, true, async {
			Ok((b"still-served".to_vec(), "image/png".to_string()))
		}).await.expect("cache write failure does not fail image response");
		assert_eq!(served.0, b"still-served");
		assert!(read_page_original(&state, blocked_chapter, 0, blocked_source, &blocked_content).await.is_none());
	}

	#[tokio::test]
	async fn clear_removes_page_cache_but_preserves_chapter_state_and_download_artifact() {
		let tmp = tempfile::tempdir().expect("tempdir");
		let db = tmp.path().join("cache.db");
		let pool = crate::db::create_pool(&format!("sqlite://{}?mode=rwc", db.display()))
			.await
			.expect("pool");
		let source: i64 = sqlx::query_scalar(
			"INSERT INTO source(key,name,wasm_path) VALUES ('source','Source','') RETURNING id",
		)
		.fetch_one(&pool)
		.await
		.expect("source");
		let manga: i64 =
			sqlx::query_scalar("INSERT INTO manga(source_id,key) VALUES (?, 'manga') RETURNING id")
				.bind(source)
				.fetch_one(&pool)
				.await
				.expect("manga");
		let chapter: i64 = sqlx::query_scalar("INSERT INTO chapter(manga_id,key,page_count,pages_analyzed_at) VALUES (?, 'chapter',2,123) RETURNING id").bind(manga).fetch_one(&pool).await.expect("chapter");
		sqlx::query(
			"INSERT INTO page(chapter_id,idx,content) VALUES (?,0,'{\"content\":\"cache\"}')",
		)
		.bind(chapter)
		.execute(&pool)
		.await
		.expect("page");
		sqlx::query("INSERT INTO chapter_user(chapter_id,user_id,last_page_read,is_bookmarked,is_downloaded) VALUES (?,1,1,1,1)").bind(chapter).execute(&pool).await.expect("progress");
		sqlx::query("INSERT INTO download(chapter_id,user_id,status,format,path) VALUES (?,1,'finished','cbz','kept.cbz')").bind(chapter).execute(&pool).await.expect("download");
		let blobs = tmp.path().join("blobs");
		let opds = tmp.path().join("opds-cbz");
		std::fs::create_dir_all(blobs.join(chapter.to_string()).join("originals/1")).expect("blobs");
		std::fs::write(blobs.join(chapter.to_string()).join("0.png"), b"image").expect("image");
		std::fs::write(
			blobs.join(chapter.to_string()).join("originals/1/bytes"),
			b"original",
		)
		.expect("original");
		std::fs::create_dir_all(&opds).expect("opds");
		std::fs::write(opds.join(chapter.to_string()), b"archive cache").expect("archive");
		reconcile_chapter(&pool, &blobs, &opds, chapter)
			.await
			.expect("reconcile");
		let before = stats(&pool, &blobs, &opds, DEFAULT_MAX_BYTES)
			.await
			.expect("stats");
		assert!(before.used_bytes > 0);
		let (cleared, used, _) = clear(&pool, &blobs, &opds).await.expect("clear");
		assert_eq!(cleared, before.used_bytes);
		assert_eq!(used, 0);
		let (pages, page_count, analyzed, progress, downloaded, bookmark, status): (i64,i64,Option<i64>,i64,i64,i64,String) = sqlx::query_as(
			"SELECT (SELECT count(*) FROM page WHERE chapter_id=c.id), c.page_count,c.pages_analyzed_at,cu.last_page_read,cu.is_downloaded,cu.is_bookmarked,d.status FROM chapter c JOIN chapter_user cu ON cu.chapter_id=c.id JOIN download d ON d.chapter_id=c.id WHERE c.id=?"
		).bind(chapter).fetch_one(&pool).await.expect("retained records");
		assert_eq!(
			(
				pages,
				page_count,
				analyzed,
				progress,
				downloaded,
				bookmark,
				status.as_str()
			),
			(0, 2, None, 1, 1, 1, "finished")
		);
		assert!(!blobs.join(chapter.to_string()).exists());
		assert!(!opds.join(chapter.to_string()).exists());
	}

	#[tokio::test]
	async fn clear_removes_zero_byte_cache_assets_and_advances_revision() {
		let tmp = tempfile::tempdir().expect("tempdir");
		let state = app_state(&tmp).await;
		let source: i64 = sqlx::query_scalar(
			"INSERT INTO source(key,name,wasm_path) VALUES ('marker-source','Source','') RETURNING id",
		)
		.fetch_one(&state.pool)
		.await
		.expect("source");
		let manga: i64 = sqlx::query_scalar(
			"INSERT INTO manga(source_id,key) VALUES (?, 'marker-manga') RETURNING id",
		)
		.bind(source)
		.fetch_one(&state.pool)
		.await
		.expect("manga");
		let chapter: i64 = sqlx::query_scalar(
			"INSERT INTO chapter(manga_id,key) VALUES (?, 'marker-chapter') RETURNING id",
		)
		.bind(manga)
		.fetch_one(&state.pool)
		.await
		.expect("chapter");
		touch(&state.pool, chapter).await.expect("touch cache");
		let blobs = state.config.page_blobs_dir();
		let opds = state.config.config_dir.join("opds-cbz");
		let marker = blobs
			.join(chapter.to_string())
			.join("originals/0/sha256");
		std::fs::create_dir_all(marker.parent().expect("marker parent"))
			.expect("asset dir");
		std::fs::write(&marker, []).expect("zero-byte cache asset");
		let before = chapter_revision(&state.pool, chapter).await.expect("before revision");
		assert!(marker.exists());

		clear(&state.pool, &blobs, &opds).await.expect("clear marker");

		assert!(!blobs.join(chapter.to_string()).exists());
		assert!(
			chapter_revision(&state.pool, chapter).await.expect("after revision") > before,
			"manual clear advances the revision for zero-byte cache assets"
		);
	}

	#[tokio::test]
	async fn manual_clear_waits_for_active_cache_read_lease() {
		let tmp = tempfile::tempdir().expect("tempdir");
		let state = app_state(&tmp).await;
		let read = state.chapter_cache_gate.read().await;
		let (started_tx, started_rx) = tokio::sync::oneshot::channel();
		let writer_state = state.clone();
		let writer = tokio::spawn(async move {
			let _ = started_tx.send(());
			clear_state(&writer_state).await
		});
		started_rx.await.expect("writer started");
		tokio::task::yield_now().await;
		assert!(
			!writer.is_finished(),
			"clear must wait on the actual AppState read lease"
		);
		drop(read);
		tokio::time::timeout(std::time::Duration::from_secs(1), writer)
			.await
			.expect("writer unblocked")
			.expect("join")
			.expect("clear");
	}

	#[tokio::test]
	async fn lru_evicts_oldest_and_skips_a_recent_active_chapter() {
		let tmp = tempfile::tempdir().expect("tempdir");
		let state = app_state(&tmp).await;
		let old = cached_chapter(&state, "old", 10, unix_now() - 900).await;
		let active = cached_chapter(&state, "active", 20, unix_now() - 800).await;
		let active_lock = state.chapter_cache_lock(active).await;
		let _active = active_lock.read().await;
		enforce_limit_with_budget(&state, 20)
			.await
			.expect("evict");
		let old_pages: i64 = sqlx::query_scalar("SELECT count(*) FROM page WHERE chapter_id=?")
			.bind(old)
			.fetch_one(&state.pool)
			.await
			.expect("old pages");
		let active_pages: i64 = sqlx::query_scalar("SELECT count(*) FROM page WHERE chapter_id=?")
			.bind(active)
			.fetch_one(&state.pool)
			.await
			.expect("active pages");
		assert_eq!(old_pages, 0, "least recently used chapter is evicted");
		assert_eq!(active_pages, 1, "active chapter is skipped");
	}

	#[test]
	fn touch_debounce_allows_first_and_rejects_repeat_within_window() {
		let now = Instant::now();
		let mut entries = HashMap::new();
		assert!(touch_debounce_allows(&mut entries, 1, now));
		assert!(!touch_debounce_allows(&mut entries, 1, now + Duration::from_secs(59)));
		assert_eq!(entries.len(), 1);
	}

	#[test]
	fn touch_debounce_allows_at_exact_window_boundary() {
		let now = Instant::now();
		let mut entries = HashMap::new();
		assert!(touch_debounce_allows(&mut entries, 1, now));
		assert!(touch_debounce_allows(&mut entries, 1, now + TOUCH_DEBOUNCE));
	}

	#[test]
	fn touch_debounce_prunes_stale_entries_at_capacity() {
		let base = Instant::now();
		let now = base + Duration::from_secs(200);
		let mut entries = HashMap::new();
		for chapter_id in 1..TOUCH_DEBOUNCE_MAX_ENTRIES as i64 {
			entries.insert(chapter_id, now);
		}
		let stale_id = TOUCH_DEBOUNCE_MAX_ENTRIES as i64;
		entries.insert(stale_id, base);
		let new_id = stale_id + 1;
		assert!(touch_debounce_allows(&mut entries, new_id, now));
		assert!(!entries.contains_key(&stale_id));
		assert!(entries.contains_key(&1));
		assert_eq!(entries.len(), TOUCH_DEBOUNCE_MAX_ENTRIES);

		let mut entries = HashMap::new();
		for chapter_id in 1..TOUCH_DEBOUNCE_MAX_ENTRIES as i64 {
			entries.insert(chapter_id, now);
		}
		entries.insert(stale_id, base);
		assert!(touch_debounce_allows(&mut entries, stale_id, now));
		assert!(entries.contains_key(&stale_id));
		assert_eq!(entries.len(), TOUCH_DEBOUNCE_MAX_ENTRIES);
	}

	#[test]
	fn touch_debounce_clears_when_capacity_is_all_fresh() {
		let now = Instant::now();
		let mut entries = HashMap::new();
		for chapter_id in 1..=TOUCH_DEBOUNCE_MAX_ENTRIES as i64 {
			entries.insert(chapter_id, now);
		}
		let new_id = TOUCH_DEBOUNCE_MAX_ENTRIES as i64 + 1;
		assert!(touch_debounce_allows(&mut entries, new_id, now));
		assert_eq!(entries.len(), 1);
		assert!(entries.contains_key(&new_id));
	}

	#[tokio::test]
	async fn touch_best_effort_writes_once_per_debounce_window() {
		let tmp = tempfile::tempdir().expect("tempdir");
		let state = app_state(&tmp).await;
		let chapter = chapter_without_cache(&state, "debounce").await;
		touch_best_effort(&state, chapter).await;
		let accessed_at: Option<i64> =
			sqlx::query_scalar("SELECT accessed_at FROM chapter_cache_state WHERE chapter_id=?")
				.bind(chapter)
				.fetch_optional(&state.pool)
				.await
				.expect("touched row");
		assert!(accessed_at.is_some(), "first touch writes the row");

		let sentinel = unix_now() - 12_345;
		sqlx::query("UPDATE chapter_cache_state SET accessed_at=? WHERE chapter_id=?")
			.bind(sentinel)
			.bind(chapter)
			.execute(&state.pool)
			.await
			.expect("sentinel");
		touch_best_effort(&state, chapter).await;
		let after_repeat: i64 =
			sqlx::query_scalar("SELECT accessed_at FROM chapter_cache_state WHERE chapter_id=?")
				.bind(chapter)
				.fetch_one(&state.pool)
				.await
				.expect("repeat row");
		assert_eq!(after_repeat, sentinel, "repeat touch inside window is debounced");

		state
			.chapter_touch_debounce
			.lock()
			.expect("debounce lock")
			.remove(&chapter);
		touch_best_effort(&state, chapter).await;
		let after_expiry: i64 =
			sqlx::query_scalar("SELECT accessed_at FROM chapter_cache_state WHERE chapter_id=?")
				.bind(chapter)
				.fetch_one(&state.pool)
				.await
				.expect("expiry row");
		assert_ne!(after_expiry, sentinel, "expired debounce writes again");
	}

	#[tokio::test]
	async fn lru_touch_and_recent_grace_are_respected_at_zero_budget() {
		let tmp = tempfile::tempdir().expect("tempdir");
		let state = app_state(&tmp).await;
		let touched = cached_chapter(&state, "touched", 10, unix_now() - 900).await;
		let older = cached_chapter(&state, "older", 10, unix_now() - 800).await;
		touch(&state.pool, touched).await.expect("touch");
		enforce_limit_with_budget(&state, 10)
			.await
			.expect("evict");
		assert_eq!(
			sqlx::query_scalar::<_, i64>("SELECT count(*) FROM page WHERE chapter_id=?")
				.bind(touched)
				.fetch_one(&state.pool)
				.await
				.expect("touched row"),
			1
		);
		assert_eq!(
			sqlx::query_scalar::<_, i64>("SELECT count(*) FROM page WHERE chapter_id=?")
				.bind(older)
				.fetch_one(&state.pool)
				.await
				.expect("older row"),
			0
		);

		let recent_a = cached_chapter(&state, "recent-a", 10, unix_now()).await;
		let recent_b = cached_chapter(&state, "recent-b", 10, unix_now()).await;
		enforce_limit_with_budget(&state, 0)
			.await
			.expect("recent grace");
		assert_eq!(
			sqlx::query_scalar::<_, i64>("SELECT count(*) FROM page WHERE chapter_id IN (?,?)")
				.bind(recent_a)
				.bind(recent_b)
				.fetch_one(&state.pool)
				.await
				.expect("recent rows"),
			2
		);
	}

	#[tokio::test]
	async fn reconciliation_counts_unicode_page_json_blobs_and_opds_and_removes_orphans() {
		let tmp = tempfile::tempdir().expect("tempdir");
		let state = app_state(&tmp).await;
		let source: i64 = sqlx::query_scalar(
			"INSERT INTO source(key,name,wasm_path) VALUES ('unicode-source','Source','') RETURNING id",
		)
		.fetch_one(&state.pool)
		.await
		.expect("source");
		let manga: i64 = sqlx::query_scalar(
			"INSERT INTO manga(source_id,key) VALUES (?, 'unicode-manga') RETURNING id",
		)
		.bind(source)
		.fetch_one(&state.pool)
		.await
		.expect("manga");
		let chapter: i64 = sqlx::query_scalar(
			"INSERT INTO chapter(manga_id,key,page_count) VALUES (?, 'unicode',1) RETURNING id",
		)
		.bind(manga)
		.fetch_one(&state.pool)
		.await
		.expect("chapter");
		let content = "{\"content\":\"漫画\"}";
		sqlx::query("INSERT INTO page(chapter_id,idx,content) VALUES (?,0,?)")
			.bind(chapter)
			.bind(content)
			.execute(&state.pool)
			.await
			.expect("page");
		let blobs = state.config.page_blobs_dir();
		let opds = state.config.config_dir.join("opds-cbz");
		std::fs::create_dir_all(blobs.join(chapter.to_string()).join("originals/0"))
			.expect("blob tree");
		std::fs::write(blobs.join(chapter.to_string()).join("0.png"), b"original")
			.expect("original");
		std::fs::write(
			blobs.join(chapter.to_string()).join("originals/0/bytes"),
			b"derived",
		)
		.expect("derived");
		std::fs::create_dir_all(&opds).expect("opds");
		std::fs::write(opds.join(chapter.to_string()), b"cbz").expect("cbz");
		std::fs::create_dir_all(blobs.join("999999")).expect("orphan");
		std::fs::write(blobs.join("999999/0.png"), b"orphan").expect("orphan bytes");
		reconcile_all(&state.pool, &blobs, &opds)
			.await
			.expect("startup reconciliation");
		let expected = content.len() as i64
			+ b"original".len() as i64
			+ b"derived".len() as i64
			+ b"cbz".len() as i64;
		let stats = stats(&state.pool, &blobs, &opds, DEFAULT_MAX_BYTES)
			.await
			.expect("stats");
		assert_eq!(stats.used_bytes, expected);
		assert_eq!(stats.chapter_count, 1);
		assert!(!blobs.join("999999").exists());
	}

	#[tokio::test]
	async fn partial_clear_invalidates_rows_reports_actual_usage_and_can_retry() {
		let tmp = tempfile::tempdir().expect("tempdir");
		let state = app_state(&tmp).await;
		let chapter = cached_chapter(&state, "retry", 10, unix_now()).await;
		let opds = state.config.config_dir.join("opds-cbz");
		std::fs::create_dir_all(opds.join(chapter.to_string())).expect("invalid cache dir");
		std::fs::write(opds.join(chapter.to_string()).join("archive"), b"remain")
			.expect("remaining data");
		let target = opds.join(chapter.to_string());
		let result = clear_inner(
			&state.pool,
			&state.config.page_blobs_dir(),
			&opds,
			Some(&target),
			vec![chapter],
		)
		.await;
		assert!(
			result.is_err(),
			"directory where an archive file belongs surfaces an error"
		);
		assert_eq!(
			sqlx::query_scalar::<_, i64>("SELECT count(*) FROM page WHERE chapter_id=?")
				.bind(chapter)
				.fetch_one(&state.pool)
				.await
				.expect("rows"),
			0
		);
		let partial_stats = stats(
			&state.pool,
			&state.config.page_blobs_dir(),
			&opds,
			DEFAULT_MAX_BYTES,
		)
		.await
		.expect("actual stats");
		assert_eq!(partial_stats.used_bytes, b"remain".len() as i64);
		assert!(partial_stats.last_error.is_some());
		std::fs::remove_dir_all(opds.join(chapter.to_string())).expect("repair cache path");
		let (_, used, _) = clear(&state.pool, &state.config.page_blobs_dir(), &opds)
			.await
			.expect("retry clear");
		assert_eq!(used, 0);
		assert_eq!(
			stats(
				&state.pool,
				&state.config.page_blobs_dir(),
				&opds,
				DEFAULT_MAX_BYTES
			)
			.await
			.expect("cleared stats")
			.last_error,
			None
		);
	}
	#[tokio::test]
	async fn zero_budget_collects_idle_working_data_despite_legacy_disabled_switch() {
		let tmp = tempfile::tempdir().expect("tempdir");
		let state = app_state(&tmp).await;
		sqlx::query("INSERT INTO setting(key,value) VALUES ('cache.chapterMaxBytes','0'),('cache.chapterLruEnabled','false')")
			.execute(&state.pool).await.expect("zero budget with legacy false");
		let idle = cached_chapter(&state, "idle-zero", 10, unix_now() - 900).await;
		let recent = cached_chapter(&state, "recent-zero", 10, unix_now()).await;
		let active = cached_chapter(&state, "active-zero", 10, unix_now() - 900).await;
		let active_lock = state.chapter_cache_lock(active).await;
		let lease = active_lock.read().await;
		let opds = state.config.opds_cbz_dir();
		std::fs::create_dir_all(&opds).expect("opds dir");
		std::fs::write(opds.join(idle.to_string()), b"archive").expect("working archive");
		let product = state.config.downloads_dir.join("kept.cbz");
		assert!(product.starts_with(tmp.path()), "test artifacts must stay under their TempDir");
		std::fs::create_dir_all(&state.config.downloads_dir).expect("downloads dir");
		std::fs::write(&product, b"finished product").expect("finished product");
		sqlx::query("INSERT INTO download(chapter_id,user_id,status,format,path) VALUES (?,1,'finished','cbz','kept.cbz')")
			.bind(idle).execute(&state.pool).await.expect("finished row");
		enforce_limit(&state).await.expect("zero budget collector");
		let pages: Vec<i64> = sqlx::query_scalar("SELECT DISTINCT chapter_id FROM page ORDER BY chapter_id")
			.fetch_all(&state.pool).await.expect("remaining pages");
		assert!(!pages.contains(&idle), "zero budget must evict idle page records");
		assert!(pages.contains(&recent), "recent working data retains its grace period");
		assert!(pages.contains(&active), "an active operation retains its working data");
		assert!(!opds.join(idle.to_string()).exists(), "idle OPDS working archives are reclaimed");
		assert!(product.exists(), "finished downloads are outside the cache budget");
		drop(lease);
		enforce_limit(&state).await.expect("collect released chapter");
		assert_eq!(sqlx::query_scalar::<_, i64>("SELECT count(*) FROM page WHERE chapter_id=?")
			.bind(active).fetch_one(&state.pool).await.expect("active pages"), 0);
	}

	#[tokio::test]
	async fn reconcile_all_matches_reconcile_chapter_and_preserves_row_metadata() {
		let tmp = tempfile::tempdir().expect("tempdir");
		let state = app_state(&tmp).await;
		let blobs = state.config.page_blobs_dir();
		let opds = state.config.config_dir.join("opds-cbz");
		std::fs::create_dir_all(&blobs).expect("blobs root");
		std::fs::create_dir_all(&opds).expect("opds root");
		let unicode = "{\"content\":\"漫画キャッシュ\"}";
		let ascii = "{\"content\":\"page-two\"}";
		let rich = chapter_without_cache(&state, "rich").await;
		for (idx, content) in [unicode, ascii].iter().enumerate() {
			sqlx::query("INSERT INTO page(chapter_id, idx, content) VALUES (?, ?, ?)")
				.bind(rich)
				.bind(idx as i64)
				.bind(*content)
				.execute(&state.pool)
				.await
				.expect("rich page");
		}
		let rich_dir = blobs.join(rich.to_string());
		std::fs::create_dir_all(rich_dir.join("originals/0")).expect("rich blobs");
		std::fs::create_dir_all(rich_dir.join("nested")).expect("nested blobs");
		std::fs::write(rich_dir.join("0.png"), b"0123456789").expect("blob");
		std::fs::write(rich_dir.join("nested/deep.bin"), b"deep!").expect("nested blob");
		std::fs::write(rich_dir.join("originals/0/bytes"), b"orig").expect("original bytes");
		std::fs::write(rich_dir.join("originals/0/mime"), b"image/png").expect("original mime");
		std::fs::write(rich_dir.join("originals/1.txt"), b"abc").expect("original extra");
		std::fs::write(opds.join(rich.to_string()), b"archive").expect("opds archive");
		sqlx::query(
			"INSERT INTO chapter_cache_state(chapter_id, bytes, page_bytes, original_bytes, \
			 blob_bytes, opds_bytes, accessed_at, revision, last_error) \
			 VALUES (?, 999, 1, 2, 3, 4, 12345, 42, 'keep me')",
		)
		.bind(rich)
		.execute(&state.pool)
		.await
		.expect("rich cache state");
		let zero = chapter_without_cache(&state, "zero").await;
		let pages_only = chapter_without_cache(&state, "pages-only").await;
		sqlx::query("INSERT INTO page(chapter_id, idx, content) VALUES (?, 0, ?)")
			.bind(pages_only)
			.bind(unicode)
			.execute(&state.pool)
			.await
			.expect("pages-only page");
		sqlx::query(
			"INSERT INTO chapter_cache_state(chapter_id, bytes, accessed_at, revision, last_error) \
			 VALUES (?, 77, 54321, 9, 'preserve')",
		)
		.bind(pages_only)
		.execute(&state.pool)
		.await
		.expect("pages-only cache state");

		for id in [rich, zero, pages_only] {
			reconcile_chapter(&state.pool, &blobs, &opds, id)
				.await
				.expect("reconcile chapter");
		}
		let rich_expected = cache_row(&state.pool, rich).await;
		let zero_expected = cache_row(&state.pool, zero).await;
		let pages_expected = cache_row(&state.pool, pages_only).await;
		let rich_pages = (unicode.len() + ascii.len()) as i64;
		assert_eq!(
			rich_expected,
			(
				rich_pages + 16 + 15 + 7,
				rich_pages,
				16,
				15,
				7,
				12345,
				42,
				Some("keep me".to_string()),
			)
		);
		assert_eq!(
			(zero_expected.0, zero_expected.1, zero_expected.2, zero_expected.3, zero_expected.4),
			(0, 0, 0, 0, 0)
		);
		assert_eq!(zero_expected.6, 1, "a new row gets the default revision");
		assert!(zero_expected.5 > 0, "a new row records access time");
		assert_eq!(zero_expected.7, None);
		assert_eq!(
			(pages_expected.1, pages_expected.2, pages_expected.3, pages_expected.4),
			(unicode.len() as i64, 0, 0, 0)
		);
		assert_eq!((pages_expected.5, pages_expected.6), (54321, 9));
		assert_eq!(pages_expected.7.as_deref(), Some("preserve"));

		sqlx::query(
			"UPDATE chapter_cache_state SET bytes = 123456, page_bytes = 111, \
			 original_bytes = 222, blob_bytes = 333, opds_bytes = 444",
		)
		.execute(&state.pool)
		.await
		.expect("corrupt accounting");
		reconcile_all(&state.pool, &blobs, &opds)
			.await
			.expect("reconcile all");
		assert_eq!(cache_row(&state.pool, rich).await, rich_expected);
		assert_eq!(cache_row(&state.pool, zero).await, zero_expected);
		assert_eq!(cache_row(&state.pool, pages_only).await, pages_expected);
	}

	#[tokio::test]
	async fn reconcile_all_handles_originals_files_noncanonical_ids_and_cleanup() {
		let tmp = tempfile::tempdir().expect("tempdir");
		let state = app_state(&tmp).await;
		let blobs = state.config.page_blobs_dir();
		let opds = state.config.config_dir.join("opds-cbz");
		std::fs::create_dir_all(&blobs).expect("blobs root");
		std::fs::create_dir_all(&opds).expect("opds root");

		let originals_file = chapter_without_cache(&state, "originals-file").await;
		let dir = blobs.join(originals_file.to_string());
		std::fs::create_dir_all(&dir).expect("chapter dir");
		std::fs::write(dir.join("0.png"), b"blob").expect("blob");
		std::fs::write(dir.join("originals"), b"not-a-dir").expect("regular originals file");

		let blob_file = chapter_without_cache(&state, "blob-file").await;
		std::fs::write(blobs.join(blob_file.to_string()), b"chapter file").expect("blob file");
		std::fs::write(opds.join(blob_file.to_string()), b"opds").expect("opds file");

		let opds_dir = chapter_without_cache(&state, "opds-dir").await;
		std::fs::create_dir_all(opds.join(opds_dir.to_string()).join("nested"))
			.expect("opds dir");
		std::fs::write(
			opds.join(opds_dir.to_string()).join("nested/archive.cbz"),
			b"nested-opds",
		)
		.expect("nested opds file");

		let previous_restore = chapter_without_cache(&state, "previous-restore").await;
		std::fs::create_dir_all(blobs.join(format!("{previous_restore}.previous")))
			.expect("previous blob dir");
		std::fs::write(
			blobs
				.join(format!("{previous_restore}.previous"))
				.join("0.png"),
			b"restored!",
		)
		.expect("previous blob file");
		std::fs::write(
			opds.join(format!("{previous_restore}.previous")),
			b"old",
		)
		.expect("previous opds file");

		let previous_discard = chapter_without_cache(&state, "previous-discard").await;
		std::fs::create_dir_all(blobs.join(previous_discard.to_string()))
			.expect("canonical blob dir");
		std::fs::write(
			blobs.join(previous_discard.to_string()).join("0.png"),
			b"keep",
		)
		.expect("canonical blob");
		std::fs::create_dir_all(blobs.join(format!("{previous_discard}.previous")))
			.expect("discarded previous dir");
		std::fs::write(
			blobs
				.join(format!("{previous_discard}.previous"))
				.join("0.png"),
			b"discard",
		)
		.expect("discarded previous file");

		let staging = chapter_without_cache(&state, "staging").await;
		std::fs::create_dir_all(
			blobs
				.join(staging.to_string())
				.join("originals/.0.staging"),
		)
		.expect("nested staging dir");
		std::fs::write(
			blobs
				.join(staging.to_string())
				.join("originals/.0.staging/bytes"),
			b"partial",
		)
		.expect("nested staging file");
		std::fs::create_dir_all(blobs.join(format!("{staging}.staging")))
			.expect("root staging dir");
		std::fs::write(blobs.join(format!("{staging}.staging/file")), b"root-staging")
			.expect("root staging file");
		std::fs::write(blobs.join(staging.to_string()).join("0.png"), b"kept!")
			.expect("kept blob");

		let noncanonical = chapter_without_cache(&state, "noncanonical").await;
		let noncanonical_name = format!("0{noncanonical}");
		assert_eq!(noncanonical_name.parse::<i64>().expect("numeric"), noncanonical);
		std::fs::create_dir_all(blobs.join(&noncanonical_name)).expect("noncanonical blob");
		std::fs::write(blobs.join(&noncanonical_name).join("0.png"), b"ignored")
			.expect("noncanonical blob file");
		std::fs::write(opds.join(&noncanonical_name), b"ignored").expect("noncanonical opds");

		std::fs::create_dir_all(blobs.join("999999")).expect("orphan blob");
		std::fs::write(blobs.join("999999/0.png"), b"orphan").expect("orphan blob file");
		std::fs::write(opds.join("888888"), b"orphan opds").expect("orphan opds file");

		reconcile_all(&state.pool, &blobs, &opds)
			.await
			.expect("reconcile all");

		let originals_file_row = cache_row(&state.pool, originals_file).await;
		assert_eq!(
			(originals_file_row.2, originals_file_row.3),
			(0, 4 + 9),
			"a regular originals file counts as blob bytes only"
		);
		let blob_file_row = cache_row(&state.pool, blob_file).await;
		assert_eq!(
			(blob_file_row.2, blob_file_row.3, blob_file_row.4),
			(0, 0, 4)
		);
		#[cfg(unix)]
		assert!(
			reconcile_chapter(&state.pool, &blobs, &opds, blob_file)
				.await
				.is_err(),
			"the per-chapter helper probes <file>/originals and may surface an error where aggregate reconciliation counts 0"
		);
		let opds_dir_row = cache_row(&state.pool, opds_dir).await;
		assert_eq!(opds_dir_row.4, b"nested-opds".len() as i64);
		let previous_restore_row = cache_row(&state.pool, previous_restore).await;
		assert_eq!(
			(previous_restore_row.3, previous_restore_row.4),
			(b"restored!".len() as i64, 3)
		);
		let previous_discard_row = cache_row(&state.pool, previous_discard).await;
		assert_eq!(previous_discard_row.3, b"keep".len() as i64);
		assert!(!blobs.join(format!("{previous_discard}.previous")).exists());
		let staging_row = cache_row(&state.pool, staging).await;
		assert_eq!(staging_row.3, b"kept!".len() as i64);
		assert!(!blobs.join(format!("{staging}.staging")).exists());
		assert!(
			!blobs
				.join(staging.to_string())
				.join("originals/.0.staging")
				.exists()
		);
		let noncanonical_row = cache_row(&state.pool, noncanonical).await;
		assert_eq!(
			(noncanonical_row.2, noncanonical_row.3, noncanonical_row.4),
			(0, 0, 0),
			"only canonical numeric entry names are counted"
		);
		assert!(!blobs.join("999999").exists());
		assert!(!opds.join("888888").exists());
	}

	#[cfg(unix)]
	#[tokio::test]
	async fn reconcile_all_skips_symlinks_and_symlinked_chapter_dirs() {
		use std::os::unix::fs::symlink;
		let tmp = tempfile::tempdir().expect("tempdir");
		let state = app_state(&tmp).await;
		let blobs = state.config.page_blobs_dir();
		let opds = state.config.config_dir.join("opds-cbz");
		std::fs::create_dir_all(&blobs).expect("blobs root");
		std::fs::create_dir_all(&opds).expect("opds root");
		let external_file = tmp.path().join("external.bin");
		std::fs::write(&external_file, vec![b'e'; 100]).expect("external file");
		let external_dir = tmp.path().join("external-dir");
		std::fs::create_dir_all(external_dir.join("originals/0")).expect("external dir");
		std::fs::write(external_dir.join("0.png"), vec![b'x'; 100]).expect("external blob");
		std::fs::write(external_dir.join("originals/0/bytes"), b"orig!!")
			.expect("external original");

		let nested = chapter_without_cache(&state, "symlink-nested").await;
		let nested_dir = blobs.join(nested.to_string());
		std::fs::create_dir_all(nested_dir.join("originals/0")).expect("nested dirs");
		std::fs::write(nested_dir.join("0.png"), b"12345").expect("nested blob");
		std::fs::write(nested_dir.join("originals/0/bytes"), b"orig").expect("nested original");
		symlink(&external_file, nested_dir.join("linked-file")).expect("file symlink");
		symlink(&external_dir, nested_dir.join("linked-dir")).expect("dir symlink");
		symlink(&external_file, nested_dir.join("originals/linked")).expect("original symlink");
		symlink(&external_file, opds.join(nested.to_string())).expect("opds symlink");

		let linked_chapter = chapter_without_cache(&state, "symlink-chapter").await;
		symlink(&external_dir, blobs.join(linked_chapter.to_string()))
			.expect("chapter symlink");
		std::fs::write(opds.join(linked_chapter.to_string()), b"ok").expect("opds file");

		let linked_originals = chapter_without_cache(&state, "symlink-originals").await;
		std::fs::create_dir_all(blobs.join(linked_originals.to_string()))
			.expect("originals chapter dir");
		std::fs::write(
			blobs.join(linked_originals.to_string()).join("0.png"),
			b"abc",
		)
		.expect("originals blob");
		symlink(
			&external_dir,
			blobs.join(linked_originals.to_string()).join("originals"),
		)
		.expect("originals symlink");

		reconcile_all(&state.pool, &blobs, &opds)
			.await
			.expect("reconcile all");

		let nested_row = cache_row(&state.pool, nested).await;
		assert_eq!(
			(nested_row.2, nested_row.3, nested_row.4),
			(4, 5, 0),
			"nested symlinks and a symlinked OPDS entry are skipped"
		);
		let linked_row = cache_row(&state.pool, linked_chapter).await;
		assert_eq!(
			(linked_row.2, linked_row.3, linked_row.4),
			(0, 0, 2),
			"a symlinked chapter dir contributes nothing from its target"
		);
		let originals_row = cache_row(&state.pool, linked_originals).await;
		assert_eq!(
			(originals_row.2, originals_row.3),
			(0, 3),
			"a symlinked originals directory is not traversed"
		);
	}

	#[cfg(unix)]
	#[tokio::test]
	async fn reconcile_all_treats_symlinked_roots_as_empty() {
		use std::os::unix::fs::symlink;
		let tmp = tempfile::tempdir().expect("tempdir");
		let state = app_state(&tmp).await;
		let chapter = chapter_without_cache(&state, "root-symlink").await;
		let content = "{\"content\":\"page\"}";
		sqlx::query("INSERT INTO page(chapter_id, idx, content) VALUES (?, 0, ?)")
			.bind(chapter)
			.bind(content)
			.execute(&state.pool)
			.await
			.expect("page");
		let external_blobs = tmp.path().join("external-blobs");
		let chapter_blobs = external_blobs.join(chapter.to_string());
		std::fs::create_dir_all(chapter_blobs.join("originals/0")).expect("external chapter");
		std::fs::write(chapter_blobs.join("0.png"), b"12345").expect("external blob");
		std::fs::write(chapter_blobs.join("originals/0/bytes"), b"orig")
			.expect("external original");
		let external_opds = tmp.path().join("external-opds");
		std::fs::create_dir_all(&external_opds).expect("external opds");
		std::fs::write(external_opds.join(chapter.to_string()), b"archive")
			.expect("external archive");
		let blobs = tmp.path().join("blobs-root");
		let opds = tmp.path().join("opds-root");
		symlink(&external_blobs, &blobs).expect("blobs root symlink");
		symlink(&external_opds, &opds).expect("opds root symlink");

		let (originals, blob_bytes, opds_bytes) =
			chapter_disk_breakdown_blocking(&blobs, &opds, chapter)
				.expect("per-chapter scan follows symlinked roots");
		assert_eq!((originals, blob_bytes, opds_bytes), (4, 5, 7));

		reconcile_all(&state.pool, &blobs, &opds)
			.await
			.expect("reconcile all");
		let row = cache_row(&state.pool, chapter).await;
		assert_eq!(
			(row.0, row.1, row.2, row.3, row.4),
			(content.len() as i64, content.len() as i64, 0, 0, 0),
			"a symlinked cache root is treated as empty by aggregate reconciliation"
		);
		assert!(
			chapter_blobs.join("0.png").is_file(),
			"a symlinked root is not traversed or cleaned"
		);
	}

	#[cfg(unix)]
	#[tokio::test]
	async fn reconcile_all_propagates_filesystem_errors() {
		use std::os::unix::fs::PermissionsExt;
		let tmp = tempfile::tempdir().expect("tempdir");
		let state = app_state(&tmp).await;
		let chapter = chapter_without_cache(&state, "io-error").await;
		let blobs = state.config.page_blobs_dir();
		let opds = state.config.config_dir.join("opds-cbz");
		std::fs::create_dir_all(&blobs).expect("blobs root");
		std::fs::create_dir_all(&opds).expect("opds root");
		let blocked = blobs.join(chapter.to_string());
		std::fs::create_dir_all(&blocked).expect("blocked chapter dir");
		std::fs::write(blocked.join("0.png"), b"blob").expect("blob");
		std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o000))
			.expect("remove dir permissions");
		if std::fs::read_dir(&blocked).is_ok() {
			// Privileged users bypass the permission bits; restore and skip the IO-error branch.
			std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o755))
				.expect("restore dir permissions");
			return;
		}
		let disk_result = reconcile_disk_breakdowns(&blobs, &opds, &[chapter], &|| false);
		let scan_result = reconcile_all(&state.pool, &blobs, &opds).await;
		std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o755))
			.expect("restore dir permissions");
		assert!(
			disk_result.is_err(),
			"disk scan errors must propagate, not count as 0"
		);
		assert!(
			scan_result.is_err(),
			"reconcile_all must propagate filesystem errors"
		);
		let row_count: i64 = sqlx::query_scalar(
			"SELECT count(*) FROM chapter_cache_state WHERE chapter_id = ?",
		)
		.bind(chapter)
		.fetch_one(&state.pool)
		.await
		.expect("cache rows");
		assert_eq!(row_count, 0, "failed scan must not commit zeroed accounting");
	}

	#[tokio::test]
	async fn reconcile_all_missing_roots_still_accounts_pages() {
		let tmp = tempfile::tempdir().expect("tempdir");
		let state = app_state(&tmp).await;
		let chapter = chapter_without_cache(&state, "missing-roots").await;
		let content = "{\"content\":\"missing\"}";
		sqlx::query("INSERT INTO page(chapter_id, idx, content) VALUES (?, 0, ?)")
			.bind(chapter)
			.bind(content)
			.execute(&state.pool)
			.await
			.expect("page");
		let blobs = tmp.path().join("missing-blobs");
		let opds = tmp.path().join("missing-opds");
		reconcile_all(&state.pool, &blobs, &opds)
			.await
			.expect("reconcile with missing roots");
		let row = cache_row(&state.pool, chapter).await;
		assert_eq!(
			(row.0, row.1, row.2, row.3, row.4),
			(content.len() as i64, content.len() as i64, 0, 0, 0)
		);
	}

	#[tokio::test]
	async fn reconcile_batch_fallback_keeps_valid_rows_in_one_transaction() {
		use std::str::FromStr;
		use std::sync::atomic::{AtomicUsize, Ordering};
		let tmp = tempfile::tempdir().expect("tempdir");
		let config = crate::config::Config {
			config_dir: tmp.path().to_path_buf(),
			database_url: format!("sqlite://{}/batch.db?mode=rwc", tmp.path().display()),
			downloads_dir: tmp.path().join("downloads"),
			..crate::config::Config::default()
		};
		crate::db::create_pool(&config.database_url)
			.await
			.expect("migrated pool")
			.close()
			.await;
		let pool = sqlx::sqlite::SqlitePoolOptions::new()
			.max_connections(1)
			.connect_with(
				sqlx::sqlite::SqliteConnectOptions::from_str(&config.database_url)
					.expect("database url")
					.foreign_keys(true)
					.journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
					.synchronous(sqlx::sqlite::SqliteSynchronous::Normal)
					.busy_timeout(std::time::Duration::from_secs(30)),
			)
			.await
			.expect("single connection pool");
		let (defaults_tx, _) = tokio::sync::mpsc::unbounded_channel();
		let (cookie_tx, _) = tokio::sync::mpsc::unbounded_channel();
		let state = crate::state::AppState::new(pool, config, defaults_tx, cookie_tx);
		let mut valid = Vec::new();
		for key in ["batch-0", "batch-1", "batch-2", "batch-3"] {
			valid.push(chapter_without_cache(&state, key).await);
		}
		let missing = valid.iter().copied().max().expect("valid id") + 999_999;
		let commits = std::sync::Arc::new(AtomicUsize::new(0));
		{
			let mut conn = state.pool.acquire().await.expect("hook connection");
			let mut handle = conn.lock_handle().await.expect("locked sqlite handle");
			let commits = commits.clone();
			handle.set_commit_hook(move || {
				commits.fetch_add(1, Ordering::SeqCst);
				true
			});
		}
		let breakdown = ChapterCacheBreakdown {
			page_bytes: 11,
			original_bytes: 7,
			blob_bytes: 5,
			opds_bytes: 3,
		};
		let row = |chapter_id| ReconcileRow {
			chapter_id,
			bytes: breakdown.total(),
			breakdown,
		};
		let rows = vec![
			row(valid[0]),
			row(valid[1]),
			row(missing),
			row(valid[2]),
			row(valid[3]),
		];
		let before = unix_now();
		let failures = upsert_chunk_with_fallback(&state.pool, &rows).await;
		let after = unix_now();
		assert!(failures.is_empty(), "FK-deleted chapter is skipped: {failures:?}");
		assert_eq!(
			commits.load(Ordering::SeqCst),
			1,
			"fallback must commit all kept rows in one transaction, not per row"
		);
		for chapter_id in &valid {
			let stored = cache_row(&state.pool, *chapter_id).await;
			assert_eq!(
				(stored.0, stored.1, stored.2, stored.3, stored.4, stored.6, stored.7),
				(26, 11, 7, 5, 3, 1, None)
			);
			assert!(
				stored.5 >= before && stored.5 <= after,
				"accessed_at is bound at upsert time: {} not in {before}..={after}",
				stored.5
			);
		}
		let missing_count: i64 = sqlx::query_scalar(
			"SELECT count(*) FROM chapter_cache_state WHERE chapter_id = ?",
		)
		.bind(missing)
		.fetch_one(&state.pool)
		.await
		.expect("missing row count");
		assert_eq!(missing_count, 0);
	}

	#[tokio::test]
	async fn reconcile_all_aggregates_row_failures_and_keeps_valid_rows() {
		let tmp = tempfile::tempdir().expect("tempdir");
		let state = app_state(&tmp).await;
		let valid = chapter_without_cache(&state, "agg-valid").await;
		let bad_a = chapter_without_cache(&state, "agg-bad-a").await;
		let bad_b = chapter_without_cache(&state, "agg-bad-b").await;
		let blobs = tmp.path().join("blobs");
		let opds = tmp.path().join("opds");
		sqlx::query(&format!(
			"CREATE TRIGGER reconcile_row_failure BEFORE INSERT ON chapter_cache_state \
			 WHEN NEW.chapter_id = {bad_a} OR NEW.chapter_id = {bad_b} \
			 BEGIN SELECT RAISE(ABORT, 'injected row failure'); END"
		))
		.execute(&state.pool)
		.await
		.expect("failure trigger");
		let error = reconcile_all(&state.pool, &blobs, &opds)
			.await
			.expect_err("row failures must be aggregated into an error");
		let message = error.message();
		assert!(
			message.contains("failed for 2 chapter(s)"),
			"aggregated failure count missing: {message}"
		);
		assert!(message.contains(&format!("chapter {bad_a}:")), "{message}");
		assert!(message.contains(&format!("chapter {bad_b}:")), "{message}");
		let valid_row = cache_row(&state.pool, valid).await;
		assert_eq!(
			(valid_row.0, valid_row.1, valid_row.2, valid_row.3, valid_row.4),
			(0, 0, 0, 0, 0),
			"the valid row commits in the same batch transaction"
		);
		for chapter_id in [bad_a, bad_b] {
			let count: i64 = sqlx::query_scalar(
				"SELECT count(*) FROM chapter_cache_state WHERE chapter_id = ?",
			)
			.bind(chapter_id)
			.fetch_one(&state.pool)
			.await
			.expect("failed row count");
			assert_eq!(count, 0);
		}
	}

	#[tokio::test]
	async fn reconcile_all_upserts_chapters_across_multiple_batches() {
		let tmp = tempfile::tempdir().expect("tempdir");
		let state = app_state(&tmp).await;
		let source: i64 = sqlx::query_scalar(
			"INSERT INTO source(key,name,wasm_path) VALUES ('bulk-source','Source','') RETURNING id",
		)
		.fetch_one(&state.pool)
		.await
		.expect("source");
		let manga: i64 =
			sqlx::query_scalar("INSERT INTO manga(source_id,key) VALUES (?, 'bulk') RETURNING id")
				.bind(source)
				.fetch_one(&state.pool)
				.await
				.expect("manga");
		sqlx::query(
			"WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < 260) \
			 INSERT INTO chapter(manga_id, key, page_count) SELECT ?, 'bulk-' || n, 0 FROM seq",
		)
		.bind(manga)
		.execute(&state.pool)
		.await
		.expect("bulk chapters");
		let blobs = tmp.path().join("blobs");
		let opds = tmp.path().join("opds");
		reconcile_all(&state.pool, &blobs, &opds)
			.await
			.expect("reconcile all");
		let rows: i64 = sqlx::query_scalar(
			"SELECT count(*) FROM chapter_cache_state WHERE bytes = 0 AND page_bytes = 0 \
			 AND original_bytes = 0 AND blob_bytes = 0 AND opds_bytes = 0 \
			 AND accessed_at > 0 AND revision = 1 AND last_error IS NULL",
		)
		.fetch_one(&state.pool)
		.await
		.expect("bulk rows");
		assert_eq!(rows, 260, "every chapter gets an upserted row across batches");
	}

	#[tokio::test]
	async fn reconcile_job_tracks_status_generation_cancel_and_drop() {
		let tmp = tempfile::tempdir().expect("tempdir");
		let state = app_state(&tmp).await;
		let job = ReconcileJob::new(state.pool.clone());
		assert_eq!(job.status(), ReconcileStatus::default());
		let mut events = job.subscribe();
		let cancel_frames = job.cancel_receiver();
		let mut first = job
			.try_start()
			.await
			.expect("reserve generation")
			.expect("first start");
		let start_event = events.try_recv().expect("start event");
		assert_eq!(start_event.status, ReconcileState::Running);
		assert_eq!(start_event.generation, first.generation());
		let running = job.status();
		assert_eq!(running.status, ReconcileState::Running);
		assert_eq!(running.generation, first.generation());
		assert_eq!(running.started_at, start_event.started_at);
		assert_eq!((running.total, running.processed), (0, 0));
		assert!(running.finished_at.is_none());
		assert!(running.duration_ms.is_none());
		assert!(running.error.is_none());
		assert!(running.result.is_none());
		assert!(!running.cancel_requested);

		let rejected = match job.try_start().await.expect("reserve generation") {
			Ok(_) => panic!("running job rejects a second start"),
			Err(status) => status,
		};
		assert_eq!(rejected.status, ReconcileState::Running);
		assert_eq!(*cancel_frames.borrow(), (first.generation(), false));
		assert!(events.try_recv().is_err(), "idempotent trigger must not emit");

		// Small batches update the polled status without broadcasting an SSE progress event.
		job.progress(first.generation(), 100, 2000);
		assert!(events.try_recv().is_err(), "progress below the threshold must be coalesced");
		job.progress(first.generation(), 999, 2000);
		assert!(events.try_recv().is_err(), "progress below 1000 chapters must not emit");
		assert_eq!((job.status().total, job.status().processed), (2000, 999));
		job.progress(first.generation(), 1200, 2000);
		let progress = events.try_recv().expect("progress event");
		assert_eq!((progress.total, progress.processed), (2000, 1200));
		assert_eq!(progress.generation, first.generation());
		job.progress(first.generation(), 1400, 2000);
		assert!(events.try_recv().is_err(), "progress after the last emit below +1000 is coalesced");

		let cancelled = job.request_cancel();
		assert_eq!(cancelled.status, ReconcileState::Running);
		assert!(cancelled.cancel_requested);
		assert_eq!(*cancel_frames.borrow(), (first.generation(), true));
		let cancel_event = events.try_recv().expect("cancel event");
		assert!(cancel_event.cancel_requested);
		let repeated = job.request_cancel();
		assert_eq!(repeated, cancelled);
		assert!(events.try_recv().is_err(), "repeat cancel must not emit");

		first.finish_cancelled(10);
		let terminal = job.status();
		assert_eq!(terminal.status, ReconcileState::Cancelled);
		assert!(terminal.finished_at.is_some());
		assert!(terminal.duration_ms.is_some());
		assert_eq!(terminal.result, Some(ReconcileResult { chapters: 10 }));
		assert!(terminal.error.is_none());
		let terminal_event = events.try_recv().expect("terminal event");
		assert_eq!(terminal_event.status, ReconcileState::Cancelled);
		assert_eq!(job.request_cancel(), terminal);
		assert!(events.try_recv().is_err(), "cancel on terminal must not emit");

		let second = job
			.try_start()
			.await
			.expect("reserve generation")
			.expect("new generation after terminal");
		assert_eq!(*cancel_frames.borrow(), (second.generation(), false));
		assert!(second.generation() > first.generation());
		let start_second = events.try_recv().expect("second start event");
		assert_eq!(start_second.status, ReconcileState::Running);
		assert_eq!(start_second.generation, second.generation());
		assert_ne!(start_second.generation, start_event.generation);
		job.progress(first.generation(), 1, 5);
		first.finish_failed("stale failure".into());
		assert!(events.try_recv().is_err(), "stale generation must not emit");
		let current = job.status();
		assert_eq!(current.status, ReconcileState::Running);
		assert_eq!(current.generation, second.generation());
		assert_eq!((current.total, current.processed), (0, 0));
		assert!(current.error.is_none());

		let second_generation = second.generation();
		drop(second);
		let failed = job.status();
		assert_eq!(failed.status, ReconcileState::Failed);
		assert_eq!(
			failed.error.as_deref(),
			Some("chapter cache reconciliation task stopped unexpectedly")
		);
		assert!(failed.finished_at.is_some());
		assert!(failed.result.is_none());
		let failure_event = events.try_recv().expect("failure event");
		assert_eq!(failure_event.status, ReconcileState::Failed);
		assert_eq!(failure_event.generation, second_generation);
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn reconcile_cancel_publish_stays_ordered_before_terminal_event() {
		let tmp = tempfile::tempdir().expect("tempdir");
		let state = app_state(&tmp).await;
		let job = ReconcileJob::new(state.pool.clone());
		let mut events = job.subscribe();
		let mut first = job
			.try_start()
			.await
			.expect("reserve generation")
			.expect("first start");
		let start = events.try_recv().expect("start event");
		assert_eq!(start.status, ReconcileState::Running);

		let (entered_tx, entered_rx) = std::sync::mpsc::channel();
		let (release_tx, release_rx) = std::sync::mpsc::channel();
		let release_rx = std::sync::Mutex::new(release_rx);
		*job.publish_gate.lock().expect("publish gate") =
			Some(Arc::new(move |status: &ReconcileStatus| {
				if status.status == ReconcileState::Running && status.cancel_requested {
					let _ = entered_tx.send(());
					let _ = release_rx.lock().expect("release gate").recv();
				}
			}));

		let (entered, finished_without_state_lock) = std::thread::scope(|scope| {
			let cancel_job = job.clone();
			let cancel = scope.spawn(move || cancel_job.request_cancel());
			let entered = entered_rx
				.recv_timeout(std::time::Duration::from_secs(2))
				.is_ok();
			let (done_tx, done_rx) = std::sync::mpsc::channel();
			let finish = scope.spawn(move || {
				first.finish_completed(0);
				let _ = done_tx.send(());
			});
			// The state lock is free while the cancel publish is paused only when the
			// publish runs outside the state lock (the pre-fix ordering).
			let state_lock_free = job.inner.try_lock().map(drop).is_ok();
			let finished_without_state_lock = entered
				&& state_lock_free
				&& done_rx
					.recv_timeout(std::time::Duration::from_secs(2))
					.is_ok();
			let _ = release_tx.send(());
			cancel.join().expect("cancel thread");
			finish.join().expect("finish thread");
			(entered, finished_without_state_lock)
		});
		assert!(entered, "cancel publish never reached the test gate");
		assert!(
			!finished_without_state_lock,
			"terminal publish must wait for cancel publish to release the state lock"
		);

		let published: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
		assert_eq!(published.len(), 2, "cancel and terminal events: {published:?}");
		assert_eq!(published[0].status, ReconcileState::Running);
		assert!(published[0].cancel_requested);
		assert_eq!(published[1].status, ReconcileState::Completed);
	}

	#[tokio::test]
	async fn reconcile_job_generations_differ_within_the_same_second() {
		let tmp = tempfile::tempdir().expect("tempdir");
		let state = app_state(&tmp).await;
		let job = ReconcileJob::with_clock(
			state.pool.clone(),
			Arc::new(|| 1_700_000_000),
		);
		let mut events = job.subscribe();
		let mut first = job
			.try_start()
			.await
			.expect("reserve generation")
			.expect("first start");
		let first_status = events.try_recv().expect("first start event");
		first.finish_completed(0);
		let _ = events.try_recv().expect("first terminal event");
		let second = job
			.try_start()
			.await
			.expect("reserve generation")
			.expect("second start");
		let second_status = events.try_recv().expect("second start event");
		assert_eq!(first_status.started_at, Some(1_700_000_000));
		assert_eq!(second_status.started_at, first_status.started_at);
		assert_ne!(
			first_status.generation, second_status.generation,
			"same-second runs must still have distinct generations"
		);
		assert_eq!(second_status.generation, second.generation());
		assert_eq!(second.generation(), first.generation() + 1);
		assert_eq!(first.generation(), 1);
		drop(second);
	}

	#[tokio::test]
	async fn reconcile_job_generations_survive_new_job_and_state_on_same_database() {
		let tmp = tempfile::tempdir().expect("tempdir");
		let first_state = app_state(&tmp).await;
		let first_job = ReconcileJob::new(first_state.pool.clone());
		let mut first = first_job
			.try_start()
			.await
			.expect("reserve generation")
			.expect("first start");
		let first_generation = first.generation();
		first.finish_completed(0);
		drop(first);
		assert_eq!(first_generation, 1);
		let stored: String = sqlx::query_scalar(
			"SELECT value FROM server_state WHERE key = ?",
		)
		.bind(crate::server_state::RECONCILE_GENERATION)
		.fetch_one(&first_state.pool)
		.await
		.expect("persisted generation");
		assert_eq!(stored, "1");

		let second_job = ReconcileJob::new(first_state.pool.clone());
		let mut second = second_job
			.try_start()
			.await
			.expect("reserve generation")
			.expect("new job on same database starts after previous run");
		assert_eq!(second.generation(), first_generation + 1);
		second.finish_completed(0);
		drop(second);

		let second_state = app_state(&tmp).await;
		let mut third = second_state
			.reconcile
			.try_start()
			.await
			.expect("reserve generation")
			.expect("new state on same database starts after previous run");
		assert_eq!(third.generation(), first_generation + 2);
		third.finish_completed(0);
		drop(third);
	}

	#[tokio::test]
	async fn reconcile_cancel_between_batches_keeps_committed_rows() {
		use std::sync::atomic::{AtomicBool, Ordering};
		let tmp = tempfile::tempdir().expect("tempdir");
		let state = app_state(&tmp).await;
		let source: i64 = sqlx::query_scalar(
			"INSERT INTO source(key,name,wasm_path) VALUES ('cancel-source','Source','') RETURNING id",
		)
		.fetch_one(&state.pool)
		.await
		.expect("source");
		let manga: i64 =
			sqlx::query_scalar("INSERT INTO manga(source_id,key) VALUES (?, 'cancel') RETURNING id")
				.bind(source)
				.fetch_one(&state.pool)
				.await
				.expect("manga");
		sqlx::query(
			"WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < 260) \
			 INSERT INTO chapter(manga_id, key, page_count) SELECT ?, 'cancel-' || n, 0 FROM seq",
		)
		.bind(manga)
		.execute(&state.pool)
		.await
		.expect("bulk chapters");
		let blobs = tmp.path().join("blobs");
		let opds = tmp.path().join("opds");
		let progress = Arc::new(std::sync::Mutex::new(Vec::new()));
		let cancel = Arc::new(AtomicBool::new(false));
		let outcome = reconcile_all_controlled(
			&state.pool,
			&blobs,
			&opds,
			{
				let progress = progress.clone();
				let cancel = cancel.clone();
				move |processed, total| {
					progress
						.lock()
						.expect("progress log")
						.push((processed, total));
					if processed > 0 {
						cancel.store(true, Ordering::SeqCst);
					}
				}
			},
			{
				let cancel = cancel.clone();
				move || cancel.load(Ordering::SeqCst)
			},
		)
		.await
		.expect("controlled reconcile");
		assert_eq!(outcome, ReconcileOutcome::Cancelled { chapters: 250 });
		assert_eq!(
			&*progress.lock().expect("progress log"),
			&[(0, 260), (250, 260)]
		);
		let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM chapter_cache_state")
			.fetch_one(&state.pool)
			.await
			.expect("cache rows");
		assert_eq!(rows, 250, "only the committed batch is accounted after cancel");
	}

	#[tokio::test]
	async fn reconcile_cancel_with_accumulated_failures_reports_failure() {
		use std::sync::atomic::{AtomicBool, Ordering};
		let tmp = tempfile::tempdir().expect("tempdir");
		let state = app_state(&tmp).await;
		let source: i64 = sqlx::query_scalar(
			"INSERT INTO source(key,name,wasm_path) VALUES ('cancel-fail-source','Source','') RETURNING id",
		)
		.fetch_one(&state.pool)
		.await
		.expect("source");
		let manga: i64 = sqlx::query_scalar(
			"INSERT INTO manga(source_id,key) VALUES (?, 'cancel-fail') RETURNING id",
		)
		.bind(source)
		.fetch_one(&state.pool)
		.await
		.expect("manga");
		sqlx::query(
			"WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < 260) \
			 INSERT INTO chapter(manga_id, key, page_count) SELECT ?, 'cancel-fail-' || n, 0 FROM seq",
		)
		.bind(manga)
		.execute(&state.pool)
		.await
		.expect("bulk chapters");
		let bad: i64 = sqlx::query_scalar(
			"SELECT id FROM chapter WHERE manga_id = ? ORDER BY id LIMIT 1",
		)
		.bind(manga)
		.fetch_one(&state.pool)
		.await
		.expect("bad chapter");
		sqlx::query(&format!(
			"CREATE TRIGGER cancel_failure BEFORE INSERT ON chapter_cache_state \
			 WHEN NEW.chapter_id = {bad} \
			 BEGIN SELECT RAISE(ABORT, 'injected cancel row failure'); END"
		))
		.execute(&state.pool)
		.await
		.expect("failure trigger");
		let blobs = tmp.path().join("blobs");
		let opds = tmp.path().join("opds");
		let cancel = Arc::new(AtomicBool::new(false));
		let error = reconcile_all_controlled(
			&state.pool,
			&blobs,
			&opds,
			{
				let cancel = cancel.clone();
				move |processed, _| {
					if processed > 0 {
						cancel.store(true, Ordering::SeqCst);
					}
				}
			},
			{
				let cancel = cancel.clone();
				move || cancel.load(Ordering::SeqCst)
			},
		)
		.await
		.expect_err("cancellation must not hide accumulated batch failures");
		let message = error.message();
		assert!(message.contains("failed for 1 chapter(s)"), "{message}");
		assert!(message.contains(&format!("chapter {bad}:")), "{message}");
		let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM chapter_cache_state")
			.fetch_one(&state.pool)
			.await
			.expect("cache rows");
		assert_eq!(rows, 249, "valid rows from the committed batch stay accounted");
	}

	#[tokio::test]
	async fn orphan_cleanup_stops_when_cancelled() {
		use std::sync::atomic::{AtomicUsize, Ordering};
		let tmp = tempfile::tempdir().expect("tempdir");
		let blobs = tmp.path().join("blobs");
		let opds = tmp.path().join("opds");
		std::fs::create_dir_all(&blobs).expect("blobs root");
		std::fs::create_dir_all(&opds).expect("opds root");
		for id in 1..=100 {
			std::fs::write(blobs.join(id.to_string()), b"orphan").expect("orphan");
		}
		let checks = Arc::new(AtomicUsize::new(0));
		remove_orphans(
			&blobs,
			&opds,
			&std::collections::HashSet::new(),
			&{
				let checks = checks.clone();
				move || checks.fetch_add(1, Ordering::SeqCst) + 1 >= 25
			},
		)
		.expect("cancelled cleanup returns cleanly");
		assert!(checks.load(Ordering::SeqCst) >= 25);
		let remaining = std::fs::read_dir(&blobs).expect("blobs root").count();
		assert_eq!(remaining, 100, "cancellation before the removal pass keeps orphans");
		remove_orphans(
			&blobs,
			&opds,
			&std::collections::HashSet::new(),
			&|| false,
		)
		.expect("uncancelled cleanup");
		assert_eq!(std::fs::read_dir(&blobs).expect("blobs root").count(), 0);
	}

	#[tokio::test]
	async fn disk_breakdown_scan_stops_between_entries_when_cancelled() {
		use std::sync::atomic::{AtomicUsize, Ordering};
		let tmp = tempfile::tempdir().expect("tempdir");
		let blobs = tmp.path().join("blobs");
		let opds = tmp.path().join("opds");
		std::fs::create_dir_all(&blobs).expect("blobs root");
		std::fs::create_dir_all(&opds).expect("opds root");
		let ids: Vec<i64> = (1..=50).collect();
		for id in &ids {
			let dir = blobs.join(id.to_string());
			std::fs::create_dir_all(&dir).expect("chapter dir");
			std::fs::write(dir.join("0.png"), b"x").expect("blob");
		}
		let calls = Arc::new(AtomicUsize::new(0));
		let breakdowns = reconcile_disk_breakdowns(&blobs, &opds, &ids, &{
			let calls = calls.clone();
			move || calls.fetch_add(1, Ordering::SeqCst) + 1 >= 10
		})
		.expect("cancelled scan still returns partial result");
		assert!(
			breakdowns.len() < ids.len(),
			"scan must stop before all ids: {} of {}",
			breakdowns.len(),
			ids.len()
		);
		assert!(calls.load(Ordering::SeqCst) <= 15, "scan kept going after cancellation");
	}

	#[tokio::test]
	async fn reconcile_cancel_during_pre_scan_skips_all_upserts() {
		use std::sync::atomic::{AtomicUsize, Ordering};
		let tmp = tempfile::tempdir().expect("tempdir");
		let state = app_state(&tmp).await;
		let source: i64 = sqlx::query_scalar(
			"INSERT INTO source(key,name,wasm_path) VALUES ('scan-cancel-source','Source','') RETURNING id",
		)
		.fetch_one(&state.pool)
		.await
		.expect("source");
		let manga: i64 = sqlx::query_scalar(
			"INSERT INTO manga(source_id,key) VALUES (?, 'scan-cancel') RETURNING id",
		)
		.bind(source)
		.fetch_one(&state.pool)
		.await
		.expect("manga");
		sqlx::query(
			"WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < 200) \
			 INSERT INTO chapter(manga_id, key, page_count) SELECT ?, 'scan-cancel-' || n, 0 FROM seq",
		)
		.bind(manga)
		.execute(&state.pool)
		.await
		.expect("chapters");
		let ids: Vec<i64> =
			sqlx::query_scalar("SELECT id FROM chapter WHERE manga_id = ? ORDER BY id")
				.bind(manga)
				.fetch_all(&state.pool)
				.await
				.expect("chapter ids");
		let blobs = tmp.path().join("blobs");
		let opds = tmp.path().join("opds");
		std::fs::create_dir_all(&blobs).expect("blobs root");
		std::fs::create_dir_all(&opds).expect("opds root");
		for id in &ids {
			let dir = blobs.join(id.to_string());
			std::fs::create_dir_all(&dir).expect("chapter dir");
			std::fs::write(dir.join("0.png"), b"page").expect("blob");
		}
		let checks = Arc::new(AtomicUsize::new(0));
		let outcome = reconcile_all_controlled(
			&state.pool,
			&blobs,
			&opds,
			|_, _| {},
			{
				let checks = checks.clone();
				move || checks.fetch_add(1, Ordering::SeqCst) + 1 >= 50
			},
		)
		.await
		.expect("controlled reconcile");
		assert_eq!(outcome, ReconcileOutcome::Cancelled { chapters: 0 });
		assert!(
			checks.load(Ordering::SeqCst) >= 50,
			"cancellation predicate must be checked inside the filesystem scan"
		);
		let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM chapter_cache_state")
			.fetch_one(&state.pool)
			.await
			.expect("cache rows");
		assert_eq!(rows, 0, "cancelled pre-scan must not upsert partial rows");
	}

	#[tokio::test]
	async fn reconcile_cancel_before_first_batch_skips_upserts() {
		use std::sync::atomic::{AtomicUsize, Ordering};
		let tmp = tempfile::tempdir().expect("tempdir");
		let state = app_state(&tmp).await;
		chapter_without_cache(&state, "pre-upsert-one").await;
		chapter_without_cache(&state, "pre-upsert-two").await;
		let blobs = tmp.path().join("missing-blobs");
		let opds = tmp.path().join("missing-opds");
		let calibration_checks = Arc::new(AtomicUsize::new(0));
		let outcome = reconcile_all_controlled(
			&state.pool,
			&blobs,
			&opds,
			|_, _| {},
			{
				let checks = calibration_checks.clone();
				move || {
					checks.fetch_add(1, Ordering::SeqCst);
					false
				}
			},
		)
		.await
		.expect("calibration reconcile");
		assert_eq!(outcome, ReconcileOutcome::Completed { chapters: 2 });
		let total_checks = calibration_checks.load(Ordering::SeqCst);
		sqlx::query("DELETE FROM chapter_cache_state")
			.execute(&state.pool)
			.await
			.expect("reset cache rows");
		let checks = Arc::new(AtomicUsize::new(0));
		let threshold = total_checks.saturating_sub(1);
		let progress = Arc::new(std::sync::Mutex::new(Vec::new()));
		let outcome = reconcile_all_controlled(
			&state.pool,
			&blobs,
			&opds,
			{
				let progress = progress.clone();
				move |processed, total| {
					progress.lock().expect("progress log").push((processed, total));
				}
			},
			{
				let checks = checks.clone();
				move || checks.fetch_add(1, Ordering::SeqCst) + 1 >= threshold
			},
		)
		.await
		.expect("cancelled reconcile");
		assert_eq!(outcome, ReconcileOutcome::Cancelled { chapters: 0 });
		assert_eq!(&*progress.lock().expect("progress log"), &[(0, 2)]);
		let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM chapter_cache_state")
			.fetch_one(&state.pool)
			.await
			.expect("cache rows");
		assert_eq!(rows, 0, "cancellation before the batch loop must not upsert");
	}

	async fn wait_reconcile_terminal(job: &ReconcileJob) -> ReconcileStatus {
		let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
		loop {
			let status = job.status();
			if !matches!(status.status, ReconcileState::Running | ReconcileState::Idle) {
				return status;
			}
			assert!(
				std::time::Instant::now() < deadline,
				"reconcile did not finish: {status:?}"
			);
			tokio::time::sleep(std::time::Duration::from_millis(5)).await;
		}
	}

	#[tokio::test]
	async fn trigger_reconcile_waits_for_gate_and_cancels_idempotently() {
		let tmp = tempfile::tempdir().expect("tempdir");
		let state = app_state(&tmp).await;
		chapter_without_cache(&state, "manual-cancel").await;
		let read = state.chapter_cache_gate.read().await;
		let first = trigger_reconcile(&state).await.expect("trigger");
		assert_eq!(first.status, ReconcileState::Running);
		assert_eq!(first.generation, 1);
		assert_eq!((first.total, first.processed), (0, 0));
		tokio::task::yield_now().await;
		let second = trigger_reconcile(&state).await.expect("trigger");
		assert_eq!(second.status, ReconcileState::Running);
		assert_eq!(second.started_at, first.started_at);
		assert_eq!(second.generation, first.generation);
		assert_eq!(state.reconcile.lock().generation, 1);
		assert_eq!(
			(
				state.reconcile.status().total,
				state.reconcile.status().processed
			),
			(0, 0)
		);
		let cancel = state.reconcile.request_cancel();
		assert_eq!(cancel.status, ReconcileState::Running);
		assert!(cancel.cancel_requested);
		// Cancellation completes while the old read lease is still held; totals stay zero.
		let terminal = wait_reconcile_terminal(&state.reconcile).await;
		assert_eq!(terminal.status, ReconcileState::Cancelled);
		assert_eq!(terminal.generation, first.generation);
		assert!(terminal.cancel_requested);
		assert_eq!(terminal.total, 0);
		assert_eq!(terminal.processed, 0);
		assert_eq!(terminal.result, Some(ReconcileResult { chapters: 0 }));
		assert!(terminal.finished_at.is_some());
		assert!(terminal.duration_ms.is_some());
		assert!(terminal.error.is_none());
		// The aborted gate waiter must leave the fair queue so new readers pass immediately.
		let fresh_read = tokio::time::timeout(
			std::time::Duration::from_secs(1),
			state.chapter_cache_gate.read(),
		)
		.await
		.expect("new reader queued behind a cancelled trigger");
		drop(fresh_read);
		let next = trigger_reconcile(&state).await.expect("trigger");
		assert_eq!(next.status, ReconcileState::Running);
		assert_eq!(next.generation, first.generation + 1);
		drop(read);
		let completed = wait_reconcile_terminal(&state.reconcile).await;
		assert_eq!(completed.status, ReconcileState::Completed);
		assert_eq!((completed.total, completed.processed), (1, 1));
		assert_eq!(completed.result, Some(ReconcileResult { chapters: 1 }));
	}

	#[tokio::test]
	async fn reconcile_counts_a_chapter_under_its_own_lock_and_keeps_the_cache_readable() {
		let tmp = tempfile::tempdir().expect("tempdir");
		let state = app_state(&tmp).await;
		let chapter = chapter_without_cache(&state, "busy").await;
		let dir = state.config.page_blobs_dir().join(chapter.to_string());
		std::fs::create_dir_all(&dir).expect("chapter dir");
		std::fs::write(dir.join("0.png"), b"old").expect("old blob");
		let accounting = state.chapter_accounting_lock(chapter).await.lock_owned().await;

		trigger_reconcile(&state).await.expect("trigger");
		tokio::time::sleep(std::time::Duration::from_millis(300)).await;
		assert_eq!(
			state.reconcile.status().status,
			ReconcileState::Running,
			"the pass must wait for a chapter that is being written"
		);
		let read = tokio::time::timeout(
			std::time::Duration::from_secs(2),
			state.chapter_cache_gate.read(),
		)
		.await
		.expect("a running pass must not block readers");
		drop(read);
		std::fs::write(dir.join("0.png"), b"new size").expect("new blob");
		drop(accounting);

		let status = wait_reconcile_terminal(&state.reconcile).await;
		assert_eq!(status.status, ReconcileState::Completed);
		assert_eq!(cache_row(&state.pool, chapter).await.0, b"new size".len() as i64);
	}

	#[tokio::test]
	async fn trigger_reconcile_completes_and_releases_write_lease() {
		let tmp = tempfile::tempdir().expect("tempdir");
		let state = app_state(&tmp).await;
		chapter_without_cache(&state, "manual-one").await;
		chapter_without_cache(&state, "manual-two").await;
		let started = trigger_reconcile(&state).await.expect("trigger");
		assert_eq!(started.status, ReconcileState::Running);
		let terminal = wait_reconcile_terminal(&state.reconcile).await;
		assert_eq!(terminal.status, ReconcileState::Completed);
		assert_eq!((terminal.total, terminal.processed), (2, 2));
		assert_eq!(terminal.result, Some(ReconcileResult { chapters: 2 }));
		assert!(terminal.started_at.is_some());
		assert!(terminal.finished_at.is_some());
		assert!(terminal.duration_ms.is_some());
		assert!(terminal.error.is_none());
		assert!(!terminal.cancel_requested);
		let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
		loop {
			if state.chapter_cache_gate.try_write().is_ok() {
				break;
			}
			assert!(
				std::time::Instant::now() < deadline,
				"write lease was not released after completion"
			);
			tokio::time::sleep(std::time::Duration::from_millis(5)).await;
		}
		let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM chapter_cache_state")
			.fetch_one(&state.pool)
			.await
			.expect("cache rows");
		assert_eq!(rows, 2);
	}
}
