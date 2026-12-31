//! What the server reports about itself: health, version, pipeline
//! metrics and the audit log.

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Json;
use serde::Deserialize;

use crate::{db_blocking, AppState};

/// Liveness + readiness in one place: DB writability and per-target
/// connection state with last-sample age. status is "degraded" only
/// when the DB probe fails -- a disconnected target is operator data,
/// not instance sickness (targets are legitimately offline in normal
/// operation). Always 200, so the image's health check (`zenith
/// --health-check`) passes while the server serves; the body carries the
/// verdict.
pub(crate) async fn health(State(state): State<AppState>) -> Json<serde_json::Value> {
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    let st = state.read().await;
    let db_writable = st.db.probe_writable().is_ok();

    let mut targets = serde_json::Map::new();
    for (id, t) in &st.targets {
        let last = t
            .metrics
            .last_sample_ms
            .load(std::sync::atomic::Ordering::Relaxed);
        targets.insert(
            id.clone(),
            serde_json::json!({
                "connected": t.connected.load(std::sync::atomic::Ordering::Acquire),
                "listening": t.listening.load(std::sync::atomic::Ordering::Acquire),
                "last_sample_age_ms":
                    if last > 0 { Some(now_ms.saturating_sub(last)) } else { None },
                "db_write_failures": t
                    .metrics
                    .db_write_failures
                    .load(std::sync::atomic::Ordering::Relaxed),
            }),
        );
    }

    Json(serde_json::json!({
        "status": if db_writable { "ok" } else { "degraded" },
        "version": env!("CARGO_PKG_VERSION"),
        "db_writable": db_writable,
        "targets": targets,
    }))
}

pub(crate) async fn server_version() -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "name": "zenith",
        "version": env!("CARGO_PKG_VERSION"),
        "description": "Real-time operations interface for Apex CSF",
    }))
}

/// Per-target pipeline counters. The numbers answer "did we lose data,
/// and at which stage": decoded vs dedup-dropped vs lag-dropped vs
/// written vs failed, plus command round-trip accounting. Every stage
/// that can drop or fail reports here; nothing in the pipeline is
/// allowed to lose data uncounted.
pub(crate) async fn get_metrics(State(state): State<AppState>) -> Json<serde_json::Value> {
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    let st = state.read().await;
    let mut targets = serde_json::Map::new();
    for (id, t) in &st.targets {
        let mut snap = t.metrics.snapshot(now_ms);
        snap["connected"] =
            serde_json::json!(t.connected.load(std::sync::atomic::Ordering::Acquire));
        snap["listening"] =
            serde_json::json!(t.listening.load(std::sync::atomic::Ordering::Acquire));
        targets.insert(id.clone(), snap);
    }
    Json(serde_json::json!({ "targets": targets }))
}

#[derive(Deserialize)]
pub(crate) struct AuditQuery {
    #[serde(default = "default_audit_limit")]
    limit: usize,
    #[serde(default)]
    offset: usize,
}

pub(crate) fn default_audit_limit() -> usize {
    100
}

pub(crate) async fn list_audit(
    State(state): State<AppState>,
    axum::extract::Query(query): axum::extract::Query<AuditQuery>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let st = state.read().await;
    let db = st.db.clone();
    drop(st);
    let limit = query.limit.min(1000);
    let offset = query.offset;
    let entries = db_blocking(db, move |db| db.query_audit(limit, offset)).await?;
    Ok(Json(serde_json::json!({ "entries": entries })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::*;

    use serde_json::json;

    use crate::record_audit;

    /// @test The version route names the server and the package version
    /// it was built from.
    #[tokio::test]
    async fn the_version_route_reports_the_package_version() {
        let server = Server::new(APEX_TARGET);
        let (status, body) = server.get("/api/version").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let version = parsed(&body);
        assert_eq!(version["name"], "zenith");
        assert_eq!(version["version"], env!("CARGO_PKG_VERSION"));
    }

    /// @test The audit route lists entries newest first, a page at a
    /// time: `limit` entries from `offset`, a hundred when no limit is
    /// given.
    #[tokio::test]
    async fn the_audit_log_is_listed_newest_first_a_page_at_a_time() {
        let server = Server::new(APEX_TARGET);
        for n in 0..105 {
            record_audit(
                &server.db,
                "operator",
                &format!("action-{n}"),
                Some("target-0"),
                None,
                "ok",
                None,
            );
        }
        let actions = |body: &str| -> Vec<String> {
            parsed(body)["entries"]
                .as_array()
                .unwrap()
                .iter()
                .map(|e| e["action"].as_str().unwrap().to_string())
                .collect()
        };

        let (status, body) = server.get("/api/audit").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let page = actions(&body);
        assert_eq!(page.len(), 100);
        assert_eq!(
            (page[0].as_str(), page[99].as_str()),
            ("action-104", "action-5")
        );

        let (status, body) = server.get("/api/audit?limit=2&offset=3").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(actions(&body), ["action-101", "action-100"]);
        let entry = &parsed(&body)["entries"][0];
        assert_eq!(
            (&entry["actor"], &entry["target_id"], &entry["status"]),
            (&json!("operator"), &json!("target-0"), &json!("ok"))
        );
    }

    /// @test The metrics route gives every target its pipeline counters
    /// and its link's state.
    #[tokio::test]
    async fn the_metrics_route_reports_each_target_with_its_link_state() {
        let server = Server::new(TWO_TARGETS);
        {
            let st = server.state.read().await;
            st.targets["target-1"]
                .connected
                .store(true, std::sync::atomic::Ordering::Release);
        }
        let (status, body) = server.get("/api/metrics").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let metrics = parsed(&body);
        let targets = metrics["targets"].as_object().unwrap();
        assert_eq!(targets.len(), 2, "{body}");
        assert_eq!(
            (
                &targets["target-0"]["connected"],
                &targets["target-0"]["listening"],
                &targets["target-1"]["connected"]
            ),
            (&json!(false), &json!(false), &json!(true))
        );
        assert_eq!(targets["target-0"]["decoded_samples"], 0);
        assert_eq!(targets["target-0"]["last_sample_age_ms"], json!(null));
    }
}
