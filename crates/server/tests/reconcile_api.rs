mod common;

use axum::Router;
use axum::http::StatusCode;
use common::{
	TestApp, base_config, connect_sse, fixture_dir, read_sse_kind, request, serve_app,
};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::{Duration, Instant};
use sumidoku_server::build_app_with_state;
use sumidoku_server::state::AppState;

async fn state_app() -> (TestApp, Arc<AppState>) {
	let tmp = tempfile::tempdir().expect("tempdir");
	let source_dir = tmp.path().join("sources").join("en.example-source");
	std::fs::create_dir_all(&source_dir).expect("mkdir source dir");
	for file in ["source.json", "main.wasm"] {
		std::fs::copy(fixture_dir().join(file), source_dir.join(file)).expect("copy fixture");
	}
	let config = base_config(&tmp);
	let db_path = tmp.path().join("test.db");
	let (app, state) = build_app_with_state(config).await.expect("build app");
	state.wait_for_startup_reconcile().await;
	(TestApp::new(app, tmp, db_path), state)
}

async fn seed_chapters(state: &AppState, count: i64) -> Vec<i64> {
	let source: i64 = sqlx::query_scalar(
		"INSERT INTO source(key,name,wasm_path) VALUES ('reconcile-test','Source','') RETURNING id",
	)
	.fetch_one(&state.pool)
	.await
	.expect("source");
	let manga: i64 =
		sqlx::query_scalar("INSERT INTO manga(source_id,key) VALUES (?, 'reconcile-manga') RETURNING id")
			.bind(source)
			.fetch_one(&state.pool)
			.await
			.expect("manga");
	sqlx::query(
		"WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < ?) \
		 INSERT INTO chapter(manga_id, key, page_count) SELECT ?, 'reconcile-' || n, 0 FROM seq",
	)
	.bind(count)
	.bind(manga)
	.execute(&state.pool)
	.await
	.expect("chapters");
	sqlx::query_scalar("SELECT id FROM chapter WHERE manga_id = ? ORDER BY id")
		.bind(manga)
		.fetch_all(&state.pool)
		.await
		.expect("chapter ids")
}

async fn wait_reconcile_status(app: &Router, done: impl Fn(&Value) -> bool) -> Value {
	let deadline = Instant::now() + Duration::from_secs(10);
	loop {
		let (status, body) = request(app, "GET", "/api/v1/cache/chapters/reconcile", None).await;
		assert_eq!(status, StatusCode::OK);
		if done(&body) {
			return body;
		}
		assert!(
			Instant::now() < deadline,
			"timed out waiting for reconcile status; last: {body}"
		);
		tokio::time::sleep(Duration::from_millis(10)).await;
	}
}

async fn read_reconcile_event(
	stream: &mut tokio::net::TcpStream,
	rest: &mut Vec<u8>,
) -> Value {
	tokio::time::timeout(Duration::from_secs(10), read_sse_kind(stream, rest, "reconcile"))
		.await
		.expect("reconcile event timeout")
}

#[tokio::test]
async fn cancelling_startup_reconcile_finalizes_cancelled_and_releases_startup_gate() {
	let tmp = tempfile::tempdir().expect("tempdir");
	let config = base_config(&tmp);
	{
		let pool = sumidoku_server::db::create_pool(&config.database_url)
			.await
			.expect("seed pool");
		let source: i64 = sqlx::query_scalar(
			"INSERT INTO source(key,name,wasm_path) VALUES ('startup-cancel','Source','') RETURNING id",
		)
		.fetch_one(&pool)
		.await
		.expect("source");
		let manga: i64 = sqlx::query_scalar(
			"INSERT INTO manga(source_id,key) VALUES (?, 'startup-cancel') RETURNING id",
		)
		.bind(source)
		.fetch_one(&pool)
		.await
		.expect("manga");
		sqlx::query(
			"INSERT INTO chapter(manga_id, key, page_count) VALUES (?, 'startup-cancel-1', 0), \
			 (?, 'startup-cancel-2', 0)",
		)
		.bind(manga)
		.bind(manga)
		.execute(&pool)
		.await
		.expect("chapters");
		pool.close().await;
	}
	let (app, state) = build_app_with_state(config).await.expect("build app");
	let cancelled = state.reconcile.request_cancel();
	assert_eq!(cancelled.status, sumidoku_server::cache::ReconcileState::Running);
	assert_eq!(cancelled.generation, 1);
	assert!(cancelled.cancel_requested);
	tokio::time::timeout(Duration::from_secs(5), state.wait_for_startup_reconcile())
		.await
		.expect("startup reconcile completion watch");
	let terminal = state.reconcile.status();
	assert_eq!(terminal.status, sumidoku_server::cache::ReconcileState::Cancelled);
	assert_eq!(terminal.generation, 1);
	assert_eq!(terminal.total, 2);
	assert_eq!(terminal.processed, 0);
	assert_eq!(terminal.result, Some(sumidoku_server::cache::ReconcileResult { chapters: 0 }));
	assert!(terminal.finished_at.is_some());
	assert!(terminal.error.is_none());
	assert!(
		state.chapter_cache_gate.try_write().is_ok(),
		"cancelled startup reconcile must release the cache gate"
	);
	let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM chapter_cache_state")
		.fetch_one(&state.pool)
		.await
		.expect("cache rows");
	assert_eq!(rows, 0, "cancelled startup must not leave partial accounting behind");

	let (status, restarted) =
		request(&app, "POST", "/api/v1/cache/chapters/reconcile", None).await;
	assert_eq!(status, StatusCode::OK);
	assert_eq!(restarted["status"], "running");
	assert_eq!(restarted["generation"], 2);
	let completed = wait_reconcile_status(&app, |body| body["status"] == "completed").await;
	assert_eq!(completed["generation"], 2);
	assert_eq!(completed["total"], 2);
	assert_eq!(completed["processed"], 2);
	assert_eq!(completed["result"], json!({"chapters": 2}));
	let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM chapter_cache_state")
		.fetch_one(&state.pool)
		.await
		.expect("cache rows");
	assert_eq!(rows, 2, "the next run accounts every chapter");
}

#[tokio::test]
async fn reconcile_routes_report_status_and_control_runs() {
	let (t, state) = state_app().await;
	let app = t.app.clone();

	let (status, initial) = request(&app, "GET", "/api/v1/cache/chapters/reconcile", None).await;
	assert_eq!(status, StatusCode::OK);
	assert_eq!(initial["status"], "completed");
	assert_eq!(initial["total"], 0);
	assert_eq!(initial["processed"], 0);
	let initial_generation = initial["generation"].as_u64().expect("initial generation");
	assert_eq!(initial_generation, 1, "startup reconciliation is generation 1");
	assert!(initial["startedAt"].as_i64().is_some());
	assert!(initial["finishedAt"].as_i64().is_some());
	assert!(initial["durationMs"].as_i64().is_some());
	assert!(initial["error"].is_null());
	assert_eq!(initial["result"], json!({"chapters": 0}));
	assert_eq!(initial["cancelRequested"], false);

	let (status, terminal_cancel) =
		request(&app, "POST", "/api/v1/cache/chapters/reconcile/cancel", None).await;
	assert_eq!(status, StatusCode::OK);
	assert_eq!(terminal_cancel, initial, "cancel on terminal status is a no-op");

	seed_chapters(&state, 2).await;
	let read = state.chapter_cache_gate.read().await;
	let (status, started) = request(&app, "POST", "/api/v1/cache/chapters/reconcile", None).await;
	assert_eq!(status, StatusCode::OK);
	assert_eq!(started["status"], "running");
	assert_eq!(started["generation"], initial_generation + 1);
	assert_eq!(started["total"], 0);
	assert_eq!(started["processed"], 0);
	assert!(started["startedAt"].as_i64().is_some());
	assert!(started["finishedAt"].is_null());
	assert!(started["durationMs"].is_null());
	assert!(started["error"].is_null());
	assert!(started["result"].is_null());
	assert_eq!(started["cancelRequested"], false);

	let (status, repeated) = request(&app, "POST", "/api/v1/cache/chapters/reconcile", None).await;
	assert_eq!(status, StatusCode::OK);
	assert_eq!(repeated["status"], "running");
	assert_eq!(repeated["startedAt"], started["startedAt"]);
	assert_eq!(repeated["generation"], started["generation"]);
	assert_eq!(repeated["total"], 0, "second trigger must not start a second run");

	let (status, queried) = request(&app, "GET", "/api/v1/cache/chapters/reconcile", None).await;
	assert_eq!(status, StatusCode::OK);
	assert_eq!(queried["startedAt"], started["startedAt"]);
	assert_eq!(queried["generation"], started["generation"]);

	let (status, cancel_requested) =
		request(&app, "POST", "/api/v1/cache/chapters/reconcile/cancel", None).await;
	assert_eq!(status, StatusCode::OK);
	assert_eq!(cancel_requested["status"], "running");
	assert_eq!(cancel_requested["cancelRequested"], true);
	let (status, repeated_cancel) =
		request(&app, "POST", "/api/v1/cache/chapters/reconcile/cancel", None).await;
	assert_eq!(status, StatusCode::OK);
	assert_eq!(repeated_cancel, cancel_requested);

	// Cancellation while the trigger waits for the gate finalizes without touching chapters.
	let cancelled = wait_reconcile_status(&app, |body| body["status"] != "running").await;
	assert_eq!(cancelled["status"], "cancelled");
	assert_eq!(cancelled["generation"], started["generation"]);
	assert_eq!(cancelled["cancelRequested"], true);
	assert_eq!(cancelled["total"], 0);
	assert_eq!(cancelled["processed"], 0);
	assert_eq!(cancelled["result"], json!({"chapters": 0}));
	assert!(cancelled["finishedAt"].as_i64().is_some());
	assert!(cancelled["durationMs"].as_i64().is_some());
	assert!(cancelled["error"].is_null());
	let fresh_read = tokio::time::timeout(Duration::from_secs(2), state.chapter_cache_gate.read())
		.await
		.expect("cancelled trigger must leave the fair gate queue");
	drop(fresh_read);
	drop(read);

	let (status, cancel_after_terminal) =
		request(&app, "POST", "/api/v1/cache/chapters/reconcile/cancel", None).await;
	assert_eq!(status, StatusCode::OK);
	assert_eq!(cancel_after_terminal, cancelled);

	let (status, restarted) = request(&app, "POST", "/api/v1/cache/chapters/reconcile", None).await;
	assert_eq!(status, StatusCode::OK);
	assert_eq!(restarted["status"], "running");
	assert_eq!(restarted["generation"], cancelled["generation"].as_u64().expect("generation") + 1);
	let completed = wait_reconcile_status(&app, |body| body["status"] == "completed").await;
	assert_eq!(completed["generation"], restarted["generation"]);
	assert_eq!(completed["total"], 2);
	assert_eq!(completed["processed"], 2);
	assert_eq!(completed["result"], json!({"chapters": 2}));
	assert_eq!(completed["cancelRequested"], false);
	assert!(completed["error"].is_null());
	let stats: Value = request(&app, "GET", "/api/v1/cache/chapters", None).await.1;
	assert_eq!(stats["chapterCount"], 0, "zero-byte chapters do not count as cached bytes");
}

#[tokio::test]
async fn reconcile_sse_emits_start_progress_cancel_and_terminal() {
	let (t, state) = state_app().await;
	let app = t.app.clone();
	seed_chapters(&state, 1260).await;
	let addr = serve_app(app.clone()).await;
	let (mut stream, mut rest) = connect_sse(addr, "/api/v1/events", None, &[]).await;
	let snapshot = read_sse_kind(&mut stream, &mut rest, "snapshot").await;
	assert_eq!(snapshot["data"]["type"], "snapshot");
	assert_eq!(snapshot["data"]["reconcile"]["status"], "completed");
	assert_eq!(snapshot["data"]["reconcile"]["total"], 0);
	let initial_generation = snapshot["data"]["reconcile"]["generation"]
		.as_u64()
		.expect("snapshot generation");

	let (status, started) = request(&app, "POST", "/api/v1/cache/chapters/reconcile", None).await;
	assert_eq!(status, StatusCode::OK);
	assert_eq!(started["generation"], initial_generation + 1);
	let mut frames = Vec::new();
	let mut ids = Vec::new();
	loop {
		let frame = read_reconcile_event(&mut stream, &mut rest).await;
		ids.push(frame["id"].as_i64().expect("event id"));
		let data = frame["data"].clone();
		frames.push(data.clone());
		if data["status"] == "completed" {
			break;
		}
	}
	assert!(ids.windows(2).all(|pair| pair[0] < pair[1]), "{ids:?}");
	assert_eq!(frames[0]["status"], "running");
	assert_eq!(frames[0]["generation"], initial_generation + 1);
	assert_eq!(frames[0]["total"], 0);
	assert_eq!(frames[0]["processed"], 0);
	assert!(frames[0]["finishedAt"].is_null());
	assert!(frames[0]["durationMs"].is_null());
	assert!(frames[0]["result"].is_null());
	assert!(
		frames
			.iter()
			.filter(|frame| frame["status"] == "running")
			.all(|frame| frame["processed"] == 0 || frame["processed"] == 1000),
		"SSE progress is throttled to >=1000 chapters: {frames:?}"
	);
	assert!(
		frames.iter().any(|frame| frame["status"] == "running"
			&& frame["total"] == 1260
			&& frame["processed"] == 1000),
		"missing throttled progress event: {frames:?}"
	);
	assert!(
		!frames.iter().any(|frame| frame["status"] == "running"
			&& frame["processed"] == 250),
		"batch-sized progress must not be recorded to SSE: {frames:?}"
	);
	let terminal = frames.last().expect("terminal frame");
	assert_eq!(terminal["status"], "completed");
	assert_eq!(terminal["generation"], initial_generation + 1);
	assert_eq!(terminal["total"], 1260);
	assert_eq!(terminal["processed"], 1260);
	assert_eq!(terminal["result"], json!({"chapters": 1260}));
	assert!(terminal["error"].is_null());
	assert_eq!(terminal["cancelRequested"], false);
	assert!(terminal["finishedAt"].as_i64().is_some());
	assert!(terminal["durationMs"].as_i64().is_some());

	let read = state.chapter_cache_gate.read().await;
	let (status, _) = request(&app, "POST", "/api/v1/cache/chapters/reconcile", None).await;
	assert_eq!(status, StatusCode::OK);
	let started = read_reconcile_event(&mut stream, &mut rest).await;
	assert_eq!(started["data"]["status"], "running");
	assert_eq!(started["data"]["total"], 0);
	assert_eq!(
		started["data"]["generation"],
		initial_generation + 2
	);
	let (status, _) = request(&app, "POST", "/api/v1/cache/chapters/reconcile/cancel", None).await;
	assert_eq!(status, StatusCode::OK);
	let cancel = read_reconcile_event(&mut stream, &mut rest).await;
	assert_eq!(cancel["data"]["status"], "running");
	assert_eq!(cancel["data"]["cancelRequested"], true);
	// The cancelled gate waiter finalizes immediately without waiting for the old reader.
	let cancelled = loop {
		let frame = read_reconcile_event(&mut stream, &mut rest).await;
		if frame["data"]["status"] == "cancelled" {
			break frame["data"].clone();
		}
	};
	drop(read);
	assert_eq!(cancelled["generation"], started["data"]["generation"]);
	assert_eq!(cancelled["cancelRequested"], true);
	assert_eq!(cancelled["total"], 0);
	assert_eq!(cancelled["processed"], 0);
	assert_eq!(cancelled["result"], json!({"chapters": 0}));
	assert!(cancelled["finishedAt"].as_i64().is_some());
	assert!(cancelled["durationMs"].as_i64().is_some());
}

#[tokio::test]
async fn downloads_summary_reports_counts_and_running_state() {
	let (t, state) = state_app().await;
	let app = t.app.clone();
	let (status, initial) = request(&app, "GET", "/api/v1/downloads/summary", None).await;
	assert_eq!(status, StatusCode::OK);
	assert_eq!(
		initial,
		json!({
			"running": true,
			"queued": 0,
			"downloading": 0,
			"paused": 0,
			"error": 0,
			"finished": 0,
		})
	);
	let (status, _) = request(&app, "POST", "/api/v1/downloads/stop", None).await;
	assert_eq!(status, StatusCode::OK);
	let chapters = seed_chapters(&state, 6).await;
	let statuses = ["queued", "downloading", "paused", "error", "finished", "finished"];
	for (index, value) in statuses.iter().enumerate() {
		if index == 5 {
			sqlx::query("INSERT INTO download(chapter_id,user_id,status,dismissed_at) VALUES (?,1,?,1)")
				.bind(chapters[index])
				.bind(value)
				.execute(&state.pool)
				.await
				.expect("dismissed download row");
		} else {
			sqlx::query("INSERT INTO download(chapter_id,user_id,status) VALUES (?,1,?)")
				.bind(chapters[index])
				.bind(value)
				.execute(&state.pool)
				.await
				.expect("download row");
		}
	}
	let (status, summary) = request(&app, "GET", "/api/v1/downloads/summary", None).await;
	assert_eq!(status, StatusCode::OK);
	assert_eq!(
		summary,
		json!({
			"running": false,
			"queued": 1,
			"downloading": 1,
			"paused": 1,
			"error": 1,
			"finished": 1,
		})
	);
	let (status, listed) = request(&app, "GET", "/api/v1/downloads", None).await;
	assert_eq!(status, StatusCode::OK);
	let rows = listed.as_array().expect("downloads array");
	assert_eq!(rows.len(), 5, "dismissed finished row is hidden from the list");
	for status_name in ["queued", "downloading", "paused", "error", "finished"] {
		let count = rows
			.iter()
			.filter(|row| row["status"] == status_name)
			.count();
		assert_eq!(summary[status_name], count as i64);
	}
}
