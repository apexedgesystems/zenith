//! Stored telemetry (history, latest values, CSV), saved layouts and the
//! live telemetry socket.

use std::net::SocketAddr;
use std::sync::Arc;

use axum::extract::ws::{WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Json};
use axum::Extension;
use serde::Deserialize;
use tokio::sync::{broadcast, watch};

use crate::core::metrics::TargetMetrics;
use crate::core::session::{EndReason, Session};
use crate::core::telemetry::TelemetrySample;
use crate::core::telemetry_socket::StreamEnd;
use crate::core::{telemetry, telemetry_socket};
use crate::storage::telemetry_db::{LayoutDelete, TelemetryDb};
use crate::{db_blocking, record_audit, AppState};

#[derive(Deserialize)]
pub(crate) struct HistoryQuery {
    #[serde(default)]
    channel: Option<String>,
    #[serde(default = "default_start")]
    start_ms: u64,
    #[serde(default = "default_end")]
    end_ms: u64,
    #[serde(default = "default_limit")]
    limit: usize,
}

/// Hard ceiling on rows any history/CSV request can materialize.
/// A request may ask for less, never more -- an unclamped limit was a
/// one-request memory exhaustion.
pub(crate) const HISTORY_LIMIT_MAX: usize = 200_000;

impl HistoryQuery {
    fn clamped_limit(&self) -> usize {
        self.limit.min(HISTORY_LIMIT_MAX)
    }
}

pub(crate) fn default_start() -> u64 {
    0
}
pub(crate) fn default_end() -> u64 {
    9_999_999_999_999
} // ~2286 AD
pub(crate) fn default_limit() -> usize {
    10000
}

pub(crate) async fn telemetry_history(
    State(state): State<AppState>,
    Path(id): Path<String>,
    axum::extract::Query(query): axum::extract::Query<HistoryQuery>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let st = state.read().await;
    if !st.targets.contains_key(&id) {
        return Err((StatusCode::NOT_FOUND, format!("Target '{}' not found", id)));
    }
    let db = st.db.clone();
    drop(st); // Release lock before DB query

    let limit = query.clamped_limit();
    let samples = db_blocking(db, move |db| {
        db.query_range(
            &id,
            query.channel.as_deref(),
            query.start_ms,
            query.end_ms,
            limit,
        )
    })
    .await?;

    Ok(Json(serde_json::json!({
        "count": samples.len(),
        "samples": samples,
    })))
}

pub(crate) async fn telemetry_latest(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let st = state.read().await;
    if !st.targets.contains_key(&id) {
        return Err((StatusCode::NOT_FOUND, format!("Target '{}' not found", id)));
    }
    let db = st.db.clone();
    drop(st);

    let samples = db
        .query_latest(&id)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("{}", e)))?;

    Ok(Json(serde_json::json!({
        "channels": samples,
    })))
}

pub(crate) async fn telemetry_layouts(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let (db, dicts, manifest, record_table) = {
        let st = state.read().await;
        let target = st
            .targets
            .get(&id)
            .ok_or((StatusCode::NOT_FOUND, format!("Target '{}' not found", id)))?;
        (
            st.db.clone(),
            target.struct_dicts.clone(),
            target.manifest.clone(),
            target.record_table.clone(),
        )
    };

    let layouts = db
        .get_layouts(&id)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("{}", e)))?;

    // Annotate each layout with channel references the current
    // dictionaries cannot produce -- after a target-config refresh,
    // saved layouts can point at renamed or removed fields, and that
    // rot should be visible in the picker instead of silently
    // rendering an empty plot.
    let uid_joins: Vec<(u32, String, Option<String>)> = manifest
        .as_ref()
        .map(|m| m.component_dict_joins())
        .unwrap_or_default();
    let uid_refs: Vec<(u32, &str, Option<&str>)> = uid_joins
        .iter()
        .map(|(u, n, k)| (*u, n.as_str(), k.as_deref()))
        .collect();
    let known: std::collections::HashSet<String> = {
        let mut d = telemetry::TelemetryDecoder::new(&dicts, &uid_refs);
        if let Some(table) = &record_table {
            d.add_record_table(table);
        }
        d.channel_names().into_iter().collect()
    };

    let annotated: Vec<serde_json::Value> = layouts
        .iter()
        .map(|l| {
            let mut v = serde_json::to_value(l).unwrap_or_default();
            let unknown: Vec<&str> = l
                .plots
                .iter()
                .flat_map(|p| p.channels.iter())
                .filter(|c| !known.contains(c.as_str()))
                .map(|c| c.as_str())
                .collect();
            v["unknown_channels"] = serde_json::json!(unknown);
            v
        })
        .collect();

    Ok(Json(serde_json::json!({ "layouts": annotated })))
}

#[derive(Deserialize)]
pub(crate) struct SaveLayoutRequest {
    name: String,
    #[serde(default = "default_grid")]
    grid: String,
    #[serde(default = "default_time_window")]
    time_window_s: u32,
    plots: Vec<crate::storage::telemetry_db::SavedPlot>,
}

pub(crate) fn default_grid() -> String {
    "1x1".to_string()
}
pub(crate) fn default_time_window() -> u32 {
    30
}

pub(crate) async fn save_telemetry_layout(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<SaveLayoutRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let st = state.read().await;
    if !st.targets.contains_key(&id) {
        return Err((StatusCode::NOT_FOUND, format!("Target '{}' not found", id)));
    }
    let db = st.db.clone();
    drop(st);

    match db.save_layout(&id, &body.name, &body.grid, body.time_window_s, &body.plots) {
        Ok(layout_id) => Ok(Json(
            serde_json::json!({ "id": layout_id, "name": body.name }),
        )),
        Err(e) => {
            // Translate name-collision-with-config to 409 so the frontend
            // can show a helpful "pick a different name" error.
            let msg = format!("{}", e);
            if msg.contains("config-sourced layout") {
                Err((StatusCode::CONFLICT, msg))
            } else {
                Err((StatusCode::INTERNAL_SERVER_ERROR, msg))
            }
        }
    }
}

pub(crate) async fn delete_telemetry_layout(
    State(state): State<AppState>,
    Path((id, layout_id)): Path<(String, i64)>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let st = state.read().await;
    if !st.targets.contains_key(&id) {
        return Err((StatusCode::NOT_FOUND, format!("Target '{}' not found", id)));
    }
    let db = st.db.clone();
    drop(st);

    let outcome = db
        .delete_layout(&id, layout_id)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("{}", e)))?;

    match outcome {
        LayoutDelete::Deleted => Ok(Json(serde_json::json!({ "deleted": layout_id }))),
        LayoutDelete::ConfigSourced => Err((
            StatusCode::BAD_REQUEST,
            "Cannot delete config-sourced layout".to_string(),
        )),
        LayoutDelete::NotFound => Err((
            StatusCode::NOT_FOUND,
            format!("Target '{}' has no layout {}", id, layout_id),
        )),
    }
}

pub(crate) async fn export_telemetry_layouts(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let st = state.read().await;
    if !st.targets.contains_key(&id) {
        return Err((StatusCode::NOT_FOUND, format!("Target '{}' not found", id)));
    }
    let db = st.db.clone();
    drop(st);

    let layouts = db
        .get_layouts(&id)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("{}", e)))?;

    // Convert to telemetry.json format
    let export: Vec<serde_json::Value> = layouts
        .iter()
        .map(|l| {
            serde_json::json!({
                "name": l.name,
                "grid": l.grid,
                "timeWindowS": l.time_window_s,
                "plots": l.plots.iter().map(|p| {
                    let mut plot = serde_json::json!({
                        "title": p.title,
                        "channels": p.channels,
                        "height": p.height,
                        "position": p.position,
                    });
                    if let Some(ymin) = p.y_min { plot["yMin"] = serde_json::json!(ymin); }
                    if let Some(ymax) = p.y_max { plot["yMax"] = serde_json::json!(ymax); }
                    if let Some(ref yl) = p.y_label { plot["yLabel"] = serde_json::json!(yl); }
                    if let Some(ref t) = p.thresholds { plot["thresholds"] = serde_json::json!(t); }
                    plot
                }).collect::<Vec<_>>(),
            })
        })
        .collect();

    Ok(Json(serde_json::json!({ "layouts": export })))
}

pub(crate) async fn telemetry_csv(
    State(state): State<AppState>,
    Path(id): Path<String>,
    axum::extract::Query(query): axum::extract::Query<HistoryQuery>,
) -> Result<
    (
        StatusCode,
        [(axum::http::header::HeaderName, String); 2],
        String,
    ),
    (StatusCode, String),
> {
    let st = state.read().await;
    if !st.targets.contains_key(&id) {
        return Err((StatusCode::NOT_FOUND, format!("Target '{}' not found", id)));
    }
    let db = st.db.clone();
    drop(st);

    // Query AND row formatting both belong on the blocking pool: at
    // the 200k-row limit the string build alone is milliseconds.
    let limit = query.clamped_limit();
    let target = id.clone();
    let csv = db_blocking(db, move |db| {
        let samples = db.query_range(
            &target,
            query.channel.as_deref(),
            query.start_ms,
            query.end_ms,
            limit,
        )?;
        // ~40 bytes/row; the clamp bounds worst case to a few MB.
        let mut csv = String::with_capacity(32 + samples.len() * 40);
        csv.push_str("timestamp_ms,channel,value\n");
        for s in &samples {
            csv.push_str(&format!("{},{},{}\n", s.timestamp_ms, s.channel, s.value));
        }
        Ok(csv)
    })
    .await?;

    Ok((
        StatusCode::OK,
        [
            (axum::http::header::CONTENT_TYPE, "text/csv".to_string()),
            (
                axum::http::header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{}_telemetry.csv\"", id),
            ),
        ],
        csv,
    ))
}

/// A telemetry socket opened with a browser session closes when that
/// session ends, and the close is audited under the session's user.
pub(crate) struct SessionTie {
    ended: watch::Receiver<Option<EndReason>>,
    user: Arc<str>,
    db: Arc<TelemetryDb>,
    source_ip: String,
}

pub(crate) async fn telemetry_ws(
    State(state): State<AppState>,
    Path(id): Path<String>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    session: Option<Extension<Session>>,
    ws: WebSocketUpgrade,
) -> Result<impl IntoResponse, (StatusCode, String)> {
    let (rx, metrics, sessions, db) = {
        let st = state.read().await;
        let target = st
            .targets
            .get(&id)
            .ok_or((StatusCode::NOT_FOUND, format!("Target '{}' not found", id)))?;
        (
            target.sample_tx.subscribe(),
            target.metrics.clone(),
            st.sessions.clone(),
            st.db.clone(),
        )
    };
    // Token and ticket sockets have no session; a session socket waits
    // on its session's end. A session that ended since the middleware
    // looked it up is refused here.
    let tie = match session {
        Some(Extension(s)) => Some(SessionTie {
            ended: sessions
                .subscribe(&s.key)
                .ok_or((StatusCode::UNAUTHORIZED, "session ended".to_string()))?,
            user: s.user.clone(),
            db,
            source_ip: addr.ip().to_string(),
        }),
        None => None,
    };

    Ok(telemetry_socket::accept(ws, move |socket| {
        handle_telemetry_ws(socket, rx, id, metrics, tie)
    }))
}

/// Run the socket (core::telemetry_socket owns the loop) and audit a
/// close that its session's end caused.
pub(crate) async fn handle_telemetry_ws(
    socket: WebSocket,
    rx: broadcast::Receiver<TelemetrySample>,
    target_id: String,
    metrics: Arc<TargetMetrics>,
    tie: Option<SessionTie>,
) {
    let (end_signal, auditor) = match tie {
        Some(t) => (Some(t.ended), Some((t.user, t.db, t.source_ip))),
        None => (None, None),
    };
    let end = telemetry_socket::stream_samples(socket, rx, &target_id, &metrics, end_signal).await;
    if let (StreamEnd::SessionEnded(reason), Some((user, db, source_ip))) = (end, auditor) {
        let _ = tokio::task::spawn_blocking(move || {
            record_audit(
                &db,
                &user,
                "close_telemetry_socket",
                Some(&target_id),
                Some(telemetry_socket::close_text(reason)),
                "ok",
                Some(&source_ip),
            )
        })
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::*;

    use axum::extract::connect_info::MockConnectInfo;
    use axum::http::{header, Method};
    use serde_json::json;
    use tower::ServiceExt;

    use crate::build_router;

    /// The samples a history body lists: (timestamp, channel, value), in
    /// the order given.
    fn listed(body: &str, member: &str) -> Vec<(u64, String, f64)> {
        parsed(body)[member]
            .as_array()
            .unwrap_or_else(|| panic!("no {member} array: {body}"))
            .iter()
            .map(|s| {
                (
                    s["timestamp_ms"].as_u64().unwrap(),
                    s["channel"].as_str().unwrap().to_string(),
                    s["value"].as_f64().unwrap(),
                )
            })
            .collect()
    }

    /// @test Stored samples are read back for their own target only, in
    /// time order: every channel or one, inside a time range, and at
    /// most the newest `limit` of the window. The CSV route gives the
    /// same rows as text under a file name carrying the target, and the
    /// latest route gives each channel's newest sample. Each of the three
    /// answers 404 for a target that does not exist.
    #[tokio::test]
    async fn stored_samples_are_read_by_target_channel_range_and_limit() {
        let server = Server::new(TWO_TARGETS);
        server
            .db
            .insert_batch(&[
                sample("A.x", 1_000, 1.0),
                sample("A.x", 2_000, 2.0),
                sample("A.y", 2_500, 20.5),
                sample("A.x", 3_000, 3.0),
                sample_of("target-1", "B.z", 2_000, 9.0),
            ])
            .unwrap();
        let row = |t: u64, channel: &str, value: f64| (t, channel.to_string(), value);
        let history = "/api/targets/target-0/telemetry/history";

        let (status, body) = server.get(history).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(parsed(&body)["count"], 4);
        assert_eq!(
            listed(&body, "samples"),
            [
                row(1_000, "A.x", 1.0),
                row(2_000, "A.x", 2.0),
                row(2_500, "A.y", 20.5),
                row(3_000, "A.x", 3.0),
            ]
        );
        for (query, expected) in [
            (
                "channel=A.x",
                vec![
                    row(1_000, "A.x", 1.0),
                    row(2_000, "A.x", 2.0),
                    row(3_000, "A.x", 3.0),
                ],
            ),
            (
                "start_ms=2000&end_ms=2500",
                vec![row(2_000, "A.x", 2.0), row(2_500, "A.y", 20.5)],
            ),
            (
                "limit=2",
                vec![row(2_500, "A.y", 20.5), row(3_000, "A.x", 3.0)],
            ),
            ("channel=A.x&limit=1", vec![row(3_000, "A.x", 3.0)]),
            ("channel=B.z", vec![]),
        ] {
            let (status, body) = server.get(&format!("{history}?{query}")).await;
            assert_eq!(status, StatusCode::OK, "{query}: {body}");
            assert_eq!(listed(&body, "samples"), expected, "{query}");
        }
        let (_, body) = server.get("/api/targets/target-1/telemetry/history").await;
        assert_eq!(listed(&body, "samples"), [row(2_000, "B.z", 9.0)]);

        let app = build_router(server.state.clone(), &[], 50).layer(MockConnectInfo(CLIENT));
        let response = app
            .oneshot(request(
                Method::GET,
                "/api/targets/target-0/telemetry/csv?channel=A.x&start_ms=2000",
                &[],
                None,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "text/csv");
        assert_eq!(
            response.headers()[header::CONTENT_DISPOSITION],
            "attachment; filename=\"target-0_telemetry.csv\""
        );
        let csv = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&csv),
            "timestamp_ms,channel,value\n2000,A.x,2\n3000,A.x,3\n"
        );

        let (status, body) = server.get("/api/targets/target-0/telemetry/latest").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let mut latest = listed(&body, "channels");
        latest.sort_by(|a, b| a.1.cmp(&b.1));
        assert_eq!(latest, [row(3_000, "A.x", 3.0), row(2_500, "A.y", 20.5)]);

        for route in ["history", "latest", "csv"] {
            let (status, body) = server
                .get(&format!("/api/targets/target-9/telemetry/{route}"))
                .await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{route}: {body}");
        }
    }

    /// @test A layout saved for a target is listed with the channels its
    /// dictionaries cannot produce, exported in the telemetry.json form
    /// with only the plot options it set, and deleted by its id. A name a
    /// config-sourced layout already holds is refused with 409, a
    /// config-sourced layout is not deleted, and each route answers 404
    /// for a target that does not exist.
    #[tokio::test]
    async fn a_saved_layout_is_listed_exported_and_deleted() {
        let server = Server::new(APEX_TARGET);
        let layouts = "/api/targets/target-0/telemetry/layouts";
        let curated: crate::core::config_manager::TelemetryConfig = serde_json::from_value(json!({
            "layouts": [{ "name": "Curated", "plots": [{ "title": "c", "channels": ["A.x"] }] }]
        }))
        .unwrap();
        assert_eq!(server.db.seed_layouts("target-0", &curated).unwrap(), 1);

        let (status, body) = server
            .post(
                &format!("{layouts}/save"),
                json!({
                    "name": "Mine",
                    "grid": "2x1",
                    "time_window_s": 60,
                    "plots": [
                        {
                            "title": "Speed",
                            "channels": ["A.x", "A.y"],
                            "height": 200,
                            "position": [0, 1],
                            "y_min": -1.5,
                            "y_label": "m/s"
                        },
                        { "title": "Bare", "channels": [], "height": 180, "position": [1, 0] }
                    ]
                }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let saved = parsed(&body);
        assert_eq!(saved["name"], "Mine");
        let id = saved["id"].as_i64().expect("the saved layout's id");

        let (status, body) = server.get(layouts).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let list = parsed(&body);
        let mine = list["layouts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|l| l["name"] == "Mine")
            .unwrap_or_else(|| panic!("the saved layout is not listed: {body}"));
        assert_eq!(
            (
                &mine["id"],
                &mine["source"],
                &mine["grid"],
                &mine["time_window_s"]
            ),
            (&json!(id), &json!("user"), &json!("2x1"), &json!(60))
        );
        // No dictionary is loaded, so every channel is one it cannot produce.
        assert_eq!(mine["unknown_channels"], json!(["A.x", "A.y"]));

        let (status, body) = server.get(&format!("{layouts}/export")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let export = parsed(&body);
        let mine = export["layouts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|l| l["name"] == "Mine")
            .unwrap_or_else(|| panic!("the saved layout is not exported: {body}"));
        assert_eq!(
            mine,
            &json!({
                "name": "Mine",
                "grid": "2x1",
                "timeWindowS": 60,
                "plots": [
                    {
                        "title": "Speed",
                        "channels": ["A.x", "A.y"],
                        "height": 200,
                        "position": [0, 1],
                        "yMin": -1.5,
                        "yLabel": "m/s"
                    },
                    { "title": "Bare", "channels": [], "height": 180, "position": [1, 0] }
                ]
            })
        );

        let (status, body) = server
            .post(
                &format!("{layouts}/save"),
                json!({ "name": "Curated", "plots": [] }),
            )
            .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        let config_id = server
            .db
            .get_layouts("target-0")
            .unwrap()
            .into_iter()
            .find(|l| l.source == "config")
            .expect("the config-sourced layout")
            .id;
        let delete = |uri: String| request(Method::DELETE, &uri, &[], None);
        let (status, body) = server.call(delete(format!("{layouts}/{config_id}"))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

        let (status, body) = server.call(delete(format!("{layouts}/{id}"))).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(parsed(&body), json!({ "deleted": id }));
        let names: Vec<String> = server
            .db
            .get_layouts("target-0")
            .unwrap()
            .into_iter()
            .map(|l| l.name)
            .collect();
        assert_eq!(names, ["Curated"]);

        let missing = "/api/targets/target-9/telemetry/layouts";
        for (label, request) in [
            ("list", request(Method::GET, missing, &[], None)),
            (
                "export",
                request(Method::GET, &format!("{missing}/export"), &[], None),
            ),
            (
                "save",
                request(
                    Method::POST,
                    &format!("{missing}/save"),
                    &[],
                    Some(json!({ "name": "x", "plots": [] })),
                ),
            ),
            ("delete", delete(format!("{missing}/{config_id}"))),
        ] {
            let (status, body) = server.call(request).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{label}: {body}");
        }
    }

    /// @test A layout is deleted only through the target it was saved
    /// for. Another target's route answers 404 and leaves the layout in
    /// place, and so does an id no layout has.
    #[tokio::test]
    async fn a_layout_is_deleted_only_through_its_own_target() {
        let server = Server::new(TWO_TARGETS);
        let id = server
            .db
            .save_layout("target-0", "Mine", "1x1", 30, &[])
            .unwrap();
        let delete = |target: &str, layout: i64| {
            request(
                Method::DELETE,
                &format!("/api/targets/{target}/telemetry/layouts/{layout}"),
                &[],
                None,
            )
        };

        let (status, body) = server.call(delete("target-1", id)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(
            server.db.get_layouts("target-0").unwrap().len(),
            1,
            "another target's route deleted the layout"
        );
        let (status, body) = server.call(delete("target-0", id + 1_000)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

        let (status, body) = server.call(delete("target-0", id)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(server.db.get_layouts("target-0").unwrap().is_empty());
    }
}
