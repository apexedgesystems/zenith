//! Storage figures and the writes that rewrite or delete stored history.

use std::net::SocketAddr;

use axum::extract::{ConnectInfo, Path, State};
use axum::http::StatusCode;
use axum::response::Json;
use serde::Deserialize;

use crate::{db_blocking, record_audit, Actor, AppState};

pub(crate) async fn telemetry_stats(
    State(state): State<AppState>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let st = state.read().await;
    let db = st.db.clone();
    let vitals = st.storage_vitals.clone();
    drop(st);

    let (main_bytes, wal_bytes) = db.file_sizes();
    let size_bytes = main_bytes + wal_bytes;
    let (count, audit_rows) = db_blocking(db, |db| Ok((db.count()?, db.audit_count()?))).await?;

    // Effective-retention picture: the cap, the measured net growth,
    // and the projection they imply. fill <= 0 (empty DB, holding at
    // the cap, or shrinking) yields no projection rather than a fake
    // one.
    let cap_bytes = vitals.cap_bytes;
    let fill_per_min = vitals
        .fill_bytes_per_min
        .load(std::sync::atomic::Ordering::Relaxed);
    let projected_secs_to_cap = if fill_per_min > 0 && size_bytes < cap_bytes {
        Some((cap_bytes - size_bytes) * 60 / fill_per_min as u64)
    } else {
        None
    };

    Ok(Json(serde_json::json!({
        "total_samples": count,
        "db_size_bytes": size_bytes,
        "db_size_mb": format!("{:.2}", size_bytes as f64 / 1_048_576.0),
        "wal_bytes": wal_bytes,
        "audit_rows": audit_rows,
        "cap_bytes": cap_bytes,
        "fill_bytes_per_min": fill_per_min,
        "projected_secs_to_cap": projected_secs_to_cap,
        "fifo_evicted_samples": vitals
            .fifo_evicted_samples
            .load(std::sync::atomic::Ordering::Relaxed),
        "retention_pruned_samples": vitals
            .retention_pruned_samples
            .load(std::sync::atomic::Ordering::Relaxed),
        "tiers": {
            "enabled": vitals.tiers.enabled,
            "full_resolution_minutes": vitals.tiers.full_resolution_minutes,
            "mid_bucket_seconds": vitals.tiers.mid_bucket_seconds,
            "mid_horizon_hours": vitals.tiers.mid_horizon_hours,
            "coarse_bucket_seconds": vitals.tiers.coarse_bucket_seconds,
            "converted_rows": vitals
                .tiered_source_rows
                .load(std::sync::atomic::Ordering::Relaxed),
            "band_rows": vitals
                .tier_band_rows
                .iter()
                .map(|a| a.load(std::sync::atomic::Ordering::Relaxed))
                .collect::<Vec<_>>(),
        },
    })))
}

pub(crate) async fn target_storage_stats(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let st = state.read().await;
    if !st.targets.contains_key(&id) {
        return Err((StatusCode::NOT_FOUND, format!("Target '{}' not found", id)));
    }
    let db = st.db.clone();
    drop(st);

    let stats = db_blocking(db, move |db| db.target_stats(&id)).await?;
    Ok(Json(serde_json::to_value(stats).unwrap_or_default()))
}

/// Rewrite stored history: the last hour stays at full resolution,
/// everything older becomes 1-minute envelope buckets. Audited like a
/// trim, since what it converts is gone.
pub(crate) async fn downsample_data(
    State(state): State<AppState>,
    axum::Extension(actor): axum::Extension<Actor>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let st = state.read().await;
    let db = st.db.clone();
    drop(st);

    let result = db_blocking(db.clone(), |db| db.downsample(3_600_000, 60_000)).await;
    let ip_str = addr.ip().to_string();
    let (detail, status) = match &result {
        Ok(r) => (
            Some(format!(
                "samples_before={} samples_after={} removed={}",
                r.samples_before, r.samples_after, r.removed
            )),
            "ok".to_string(),
        ),
        Err((_, err_msg)) => (None, format!("err: {}", err_msg)),
    };
    record_audit(
        &db,
        &actor.0,
        "downsample_telemetry",
        None,
        detail.as_deref(),
        &status,
        Some(&ip_str),
    );
    Ok(Json(serde_json::to_value(result?).unwrap_or_default()))
}

pub(crate) async fn delete_target_data(
    State(state): State<AppState>,
    axum::Extension(actor): axum::Extension<Actor>,
    Path(id): Path<String>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let st = state.read().await;
    if !st.targets.contains_key(&id) {
        return Err((StatusCode::NOT_FOUND, format!("Target '{}' not found", id)));
    }
    let db = st.db.clone();
    drop(st);

    let result = {
        let db = db.clone();
        let id = id.clone();
        tokio::task::spawn_blocking(move || db.delete_target(&id))
            .await
            .map_err(|e| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("blocking task: {e}"),
                )
            })?
    };
    let ip_str = addr.ip().to_string();
    match result {
        Ok(deleted) => {
            record_audit(
                &db,
                &actor.0,
                "delete_target_data",
                Some(&id),
                Some(&format!("deleted={}", deleted)),
                "ok",
                Some(&ip_str),
            );
            Ok(Json(
                serde_json::json!({ "deleted": deleted, "target": id }),
            ))
        }
        Err(e) => {
            let err_msg = format!("{}", e);
            record_audit(
                &db,
                &actor.0,
                "delete_target_data",
                Some(&id),
                None,
                &format!("err: {}", err_msg),
                Some(&ip_str),
            );
            Err((StatusCode::INTERNAL_SERVER_ERROR, err_msg))
        }
    }
}

#[derive(Deserialize)]
pub(crate) struct TrimRequest {
    /// Number of samples to delete (oldest first); 0 deletes none. If
    /// unset, defaults to 25% of the current sample count for this
    /// target.
    #[serde(default)]
    count: Option<usize>,
}

/// Trim the oldest N samples for a target. Used by the per-target
/// storage management UI to free space without dropping a whole target.
pub(crate) async fn trim_target_data(
    State(state): State<AppState>,
    axum::Extension(actor): axum::Extension<Actor>,
    Path(id): Path<String>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Json(body): Json<TrimRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let st = state.read().await;
    if !st.targets.contains_key(&id) {
        return Err((StatusCode::NOT_FOUND, format!("Target '{}' not found", id)));
    }
    let db = st.db.clone();
    drop(st);

    let count = match body.count {
        Some(n) => n,
        None => {
            let db = db.clone();
            let id = id.clone();
            let stats = db_blocking(db, move |db| db.target_stats(&id)).await?;
            ((stats.sample_count / 4).max(1)) as usize
        }
    };

    let ip_str = addr.ip().to_string();
    let result = {
        let db = db.clone();
        let id = id.clone();
        tokio::task::spawn_blocking(move || db.delete_oldest_for_target(&id, count))
            .await
            .map_err(|e| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("blocking task: {e}"),
                )
            })?
    };
    match result {
        Ok(deleted) => {
            record_audit(
                &db,
                &actor.0,
                "trim_target_data",
                Some(&id),
                Some(&format!("requested={} deleted={}", count, deleted)),
                "ok",
                Some(&ip_str),
            );
            Ok(Json(serde_json::json!({
                "deleted": deleted,
                "target": id,
            })))
        }
        Err(e) => {
            let err_msg = format!("{}", e);
            record_audit(
                &db,
                &actor.0,
                "trim_target_data",
                Some(&id),
                Some(&format!("requested={}", count)),
                &format!("err: {}", err_msg),
                Some(&ip_str),
            );
            Err((StatusCode::INTERNAL_SERVER_ERROR, err_msg))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::*;

    use axum::http::Method;
    use serde_json::json;

    use crate::core::telemetry::TelemetrySample;
    use crate::now_ms;

    /// @test Downsampling rewrites stored history, so it is audited like
    /// a trim: under the actor, with the rows it converted.
    #[tokio::test]
    async fn downsampling_is_audited() {
        let server = Server::new(APEX_TARGET);
        // Two samples in one minute bucket, two hours old.
        let minute = (now_ms() - 2 * 3_600_000) / 60_000 * 60_000;
        server
            .db
            .insert_batch(&[
                sample("A.x", minute, 1.0),
                sample("A.x", minute + 1_000, 3.0),
            ])
            .unwrap();

        let (status, body) = server
            .call(request(
                Method::POST,
                "/api/telemetry/downsample",
                &[],
                None,
            ))
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let audit = server.audit();
        assert_eq!(audit.len(), 1, "downsampling wrote no audit row");
        assert_eq!(
            (
                audit[0].actor.as_str(),
                audit[0].action.as_str(),
                audit[0].status.as_str()
            ),
            ("operator", "downsample_telemetry", "ok")
        );
        assert_eq!(
            audit[0].detail.as_deref(),
            Some("samples_before=2 samples_after=1 removed=1")
        );
    }

    /// @test A trim deletes the number of samples asked for, oldest
    /// first: none for a count of 0, and a quarter of the target's
    /// samples only when no count is given.
    #[tokio::test]
    async fn a_trim_deletes_what_it_is_asked_for() {
        let server = Server::new(APEX_TARGET);
        let samples: Vec<TelemetrySample> = (0..8u64)
            .map(|i| sample("A.x", 1_000 + i, i as f64))
            .collect();
        server.db.insert_batch(&samples).unwrap();
        let uri = "/api/targets/target-0/storage/trim";

        for (body, deleted, left) in [
            (json!({ "count": 0 }), 0, 8),
            (json!({}), 2, 6),
            (json!({ "count": 3 }), 3, 3),
        ] {
            let (status, answer) = server.post(uri, body.clone()).await;
            assert_eq!(status, StatusCode::OK, "{body}: {answer}");
            let answer: serde_json::Value = serde_json::from_str(&answer).unwrap();
            assert_eq!(answer["deleted"], json!(deleted), "{body}");
            assert_eq!(server.db.count().unwrap(), left, "{body}");
        }
    }

    /// @test The storage figures count what is stored: the server-wide
    /// route gives every target's samples, the audit rows and the tier
    /// settings in force, and a target's route gives its own samples,
    /// channels and time span, 404 for a target that does not exist.
    #[tokio::test]
    async fn the_storage_figures_count_what_is_stored() {
        let server = Server::new(TWO_TARGETS);
        server
            .db
            .insert_batch(&[
                sample("A.x", 10_000, 1.0),
                sample("A.y", 12_000, 2.0),
                sample("A.x", 15_000, 3.0),
                sample_of("target-1", "B.z", 11_000, 9.0),
            ])
            .unwrap();
        record_audit(&server.db, "operator", "noop", None, None, "ok", None);

        let (status, body) = server.get("/api/telemetry/stats").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let stats = parsed(&body);
        assert_eq!(stats["total_samples"], 4);
        assert_eq!(stats["audit_rows"], 1);
        assert!(stats["db_size_bytes"].as_u64().unwrap() > 0, "{body}");
        assert_eq!(stats["projected_secs_to_cap"], json!(null));
        let tiers = server.state.read().await.config.storage.tiers;
        assert_eq!(stats["tiers"]["enabled"], json!(tiers.enabled));
        assert_eq!(
            stats["tiers"]["mid_bucket_seconds"],
            json!(tiers.mid_bucket_seconds)
        );

        let (status, body) = server.get("/api/targets/target-0/storage").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let stats = parsed(&body);
        assert_eq!(
            (
                &stats["sample_count"],
                &stats["channel_count"],
                &stats["oldest_ms"],
                &stats["newest_ms"],
                &stats["span_seconds"]
            ),
            (
                &json!(3),
                &json!(2),
                &json!(10_000),
                &json!(15_000),
                &json!(5)
            )
        );
        let (status, body) = server.get("/api/targets/target-9/storage").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    }

    /// @test Deleting a target's data removes its samples and no other
    /// target's, and is audited under the actor with the count removed;
    /// for a target that does not exist it answers 404 and writes no
    /// audit row.
    #[tokio::test]
    async fn deleting_a_targets_data_leaves_the_other_targets_and_is_audited() {
        let server = Server::new(TWO_TARGETS);
        server
            .db
            .insert_batch(&[
                sample("A.x", 1_000, 1.0),
                sample("A.x", 2_000, 2.0),
                sample_of("target-1", "B.z", 2_000, 9.0),
            ])
            .unwrap();
        let delete = |id: &str| {
            request(
                Method::POST,
                &format!("/api/targets/{id}/storage/delete"),
                &[],
                None,
            )
        };

        let (status, body) = server.call(delete("target-9")).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert!(server.audit().is_empty());

        let (status, body) = server.call(delete("target-0")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(parsed(&body), json!({ "deleted": 2, "target": "target-0" }));
        assert_eq!(server.db.target_stats("target-0").unwrap().sample_count, 0);
        assert_eq!(server.db.target_stats("target-1").unwrap().sample_count, 1);
        let audit = server.audit();
        assert_eq!(audit.len(), 1);
        assert_eq!(
            (
                audit[0].actor.as_str(),
                audit[0].action.as_str(),
                audit[0].target_id.as_deref(),
                audit[0].detail.as_deref(),
                audit[0].status.as_str(),
                audit[0].source_ip.as_deref(),
            ),
            (
                "operator",
                "delete_target_data",
                Some("target-0"),
                Some("deleted=2"),
                "ok",
                Some("127.0.0.1"),
            )
        );
    }
}
