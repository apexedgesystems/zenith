//! The target list and the writes that change it or a link: connect,
//! disconnect, add, remove, and the component registry.

use std::net::SocketAddr;
use std::sync::Arc;

use axum::extract::{ConnectInfo, Path, State};
use axum::http::StatusCode;
use axum::response::Json;
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, Mutex};

use crate::core::metrics::TargetMetrics;
use crate::core::telemetry::TelemetrySample;
use crate::core::transport::{ConnectAnswer, Protocol, PushTelemetryPacket};
use crate::{
    build_link, config, do_connect_target, load_target_artifacts, record_audit,
    spawn_sample_writer, Actor, AppState, TargetState,
};

#[derive(Serialize)]
pub(crate) struct TargetInfo {
    id: String,
    name: String,
    host: String,
    port: u16,
    connected: bool,
    /// A listening carrier (tcp-listen or udp) is bound: true while it
    /// waits for its target and after the target dials in or is heard;
    /// `connected` says which. False for links that dial out.
    listening: bool,
    /// Command-surface capabilities the target's dictionaries declare
    /// (e.g. "readback"). Empty for older dictionary sets.
    capabilities: Vec<String>,
    /// Dashboard display policy from this target's config: which
    /// fields read as bad, and when (normalized field key, comparison,
    /// bound).
    health: Vec<config::HealthCheck>,
    /// Wire protocol this target speaks.
    protocol: String,
}

pub(crate) async fn list_targets(State(state): State<AppState>) -> Json<serde_json::Value> {
    let st = state.read().await;
    let mut targets: Vec<TargetInfo> = Vec::new();
    for (id, t) in &st.targets {
        // Lock-free flag read: locking the client here would make the
        // 3s frontend poll stall behind any in-flight file transfer.
        let connected = t.connected.load(std::sync::atomic::Ordering::Acquire);
        let listening = t.listening.load(std::sync::atomic::Ordering::Acquire);
        targets.push(TargetInfo {
            id: id.clone(),
            name: t.config.name.clone(),
            host: t.config.host.clone(),
            port: t.config.port,
            connected,
            listening,
            capabilities: t.struct_dicts.capabilities(),
            health: t.config.health_checks().unwrap_or_default(),
            protocol: t.config.protocol.clone(),
        });
    }
    // Sort by ID to preserve config.toml order (target-0, target-1, ...)
    targets.sort_by(|a, b| a.id.cmp(&b.id));
    Json(serde_json::json!({ "targets": targets }))
}

pub(crate) async fn connect_target(
    State(state): State<AppState>,
    axum::Extension(actor): axum::Extension<Actor>,
    Path(id): Path<String>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let (host, port, init_names, db_for_audit) = {
        let st = state.read().await;
        let target = st
            .targets
            .get(&id)
            .ok_or((StatusCode::NOT_FOUND, format!("Target '{}' not found", id)))?;
        (
            target.config.host.clone(),
            target.config.port,
            target.connect_init.as_ref().map(|ci| ci.step_names()),
            st.db.clone(),
        )
    };
    let ip_str = addr.ip().to_string();
    // The init sequence is part of what "connect" DOES to this
    // target, so the audit record names its steps.
    let details = match &init_names {
        Some(names) => format!("{}:{} (init: {})", host, port, names),
        None => format!("{}:{}", host, port),
    };

    // A link found up was not touched, so nothing is audited for it.
    let outcome = match do_connect_target(&state, &id).await {
        Ok(ConnectAnswer::Already(status)) => {
            return Ok(Json(serde_json::json!({"status": status, "target": id})));
        }
        Ok(ConnectAnswer::BroughtUp(status)) => Ok(status),
        Ok(ConnectAnswer::Failed(err_msg)) => Err((StatusCode::BAD_GATEWAY, err_msg)),
        Ok(ConnectAnswer::Refused) => {
            Err((StatusCode::SERVICE_UNAVAILABLE, "shutting down".to_string()))
        }
        Err(e) => Err(e),
    };
    let audit_status = match &outcome {
        Ok(_) => "ok".to_string(),
        Err((_, err_msg)) => format!("err: {}", err_msg),
    };
    record_audit(
        &db_for_audit,
        &actor.0,
        "connect_target",
        Some(&id),
        Some(&details),
        &audit_status,
        Some(&ip_str),
    );
    outcome.map(|status| Json(serde_json::json!({"status": status, "target": id})))
}

pub(crate) async fn disconnect_target(
    State(state): State<AppState>,
    axum::Extension(actor): axum::Extension<Actor>,
    Path(id): Path<String>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    // Snapshot and drop the write guard before touching the client
    // mutex: an in-flight upload holds that mutex, and waiting for it
    // under the write guard would stall the whole API until it ends.
    let (client, db_for_audit) = {
        let mut st = state.write().await;
        let db = st.db.clone();
        let target = st
            .targets
            .get_mut(&id)
            .ok_or((StatusCode::NOT_FOUND, format!("Target '{}' not found", id)))?;
        if let Some(h) = target._router_handle.take() {
            h.abort();
        }
        for h in target._poll_handles.drain(..) {
            h.abort();
        }
        (target.client.clone(), db)
    };

    let mut cli = client.lock().await;
    cli.disconnect();
    drop(cli);
    record_audit(
        &db_for_audit,
        &actor.0,
        "disconnect_target",
        Some(&id),
        None,
        "ok",
        Some(&addr.ip().to_string()),
    );
    Ok(Json(
        serde_json::json!({"status": "disconnected", "target": id}),
    ))
}

#[derive(Deserialize)]
pub(crate) struct AddTargetRequest {
    name: String,
    host: String,
    #[serde(default = "default_port_9000")]
    port: u16,
    /// The target's generated artifact directory: named channels,
    /// command catalog and curated plots, found as boot finds them for
    /// a config.toml target. Add Target creates aproto-slip targets
    /// only, so a directory with a connect-init sequence is refused;
    /// stream protocols and connect-init are declared in config.toml.
    #[serde(default)]
    dir: Option<String>,
    /// Struct dictionaries alone, for a bundle that does not follow
    /// the directory convention.
    #[serde(default)]
    structs_dir: Option<String>,
}

pub(crate) fn default_port_9000() -> u16 {
    9000
}

pub(crate) async fn add_target(
    State(state): State<AppState>,
    axum::Extension(actor): axum::Extension<Actor>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Json(body): Json<AddTargetRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    if let Some(dir) = body.dir.as_deref() {
        if !std::path::Path::new(dir).is_dir() {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("target directory '{}' does not exist", dir),
            ));
        }
    }

    // Build the definition first so artifact loading goes through the
    // same resolver boot uses: an aproto-slip target added here gets
    // the channels, catalog and plots one declared in config.toml gets.
    let tc = config::TargetSection {
        name: body.name.clone(),
        host: body.host.clone(),
        port: body.port,
        dir: body.dir.clone(),
        manifest: None,
        structs_dir: body.structs_dir.clone(),
        telemetry_config: None,
        commands_config: None,
        // UI-added targets speak the default protocol; config.toml is
        // where other protocols are declared.
        protocol: crate::core::transport::Protocol::AprotoSlip
            .name()
            .to_string(),
        health: crate::config::default_health_public(),
        health_nonzero_bad: None,
        apid_map: None,
        raw_uid: None,
        carrier: "tcp".to_string(),
        listen_port: None,
        udp_listen_port: None,
        tm_frame_size: 1024,
        records_config: None,
        connect_init: None,
        auto_connect: false,
        poll: Vec::new(),
    };

    // Load artifacts BEFORE taking the write guard -- these hit the
    // filesystem and must not stall every request behind a parked
    // writer.
    let global_dicts = { state.read().await.struct_dicts.clone() };
    let artifacts =
        load_target_artifacts(&tc, &global_dicts).map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    if artifacts.connect_init.is_some() {
        return Err((
            StatusCode::BAD_REQUEST,
            "connect_init is not supported on aproto-slip; declare stream protocols \
             in config.toml"
                .to_string(),
        ));
    }

    let (push_tlm_tx, _) = broadcast::channel::<PushTelemetryPacket>(4096);
    let (sample_tx, _) = broadcast::channel::<TelemetrySample>(4096);
    let telemetry_path = tc.telemetry_path();

    let mut st = state.write().await;
    let db = st.db.clone();

    // ID scheme: config-file targets are positional (target-0,
    // target-1, ...) and stable across restarts so their DB history
    // stays addressable. Dynamically added targets get a random
    // suffix: any length-derived id can collide with an id already
    // carried by another target's telemetry rows, layouts, and audit
    // history after a remove-then-add sequence.
    let id = loop {
        let candidate = format!("target-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
        if !st.targets.contains_key(&candidate) {
            break candidate;
        }
    };

    let metrics = TargetMetrics::new();

    // Spawn DB writer for new target
    let sample_writer = spawn_sample_writer(
        id.clone(),
        st.db.clone(),
        sample_tx.subscribe(),
        metrics.clone(),
    );

    let mut new_client = build_link(Protocol::AprotoSlip, push_tlm_tx.clone(), &tc, None, None);
    new_client.set_metrics(metrics.clone());
    let connected = new_client.connected_handle();
    let listening = new_client.listening_handle();
    st.targets.insert(
        id.clone(),
        TargetState {
            config: tc,
            client: Arc::new(Mutex::new(new_client)),
            connected,
            listening,
            metrics,
            push_tlm_tx,
            sample_tx,
            struct_dicts: artifacts.dicts,
            manifest: artifacts.manifest,
            commands_config: artifacts.commands_config,
            connect_init: artifacts.connect_init,
            record_table: artifacts.record_table,
            _router_handle: None,
            _poll_handles: Vec::new(),
            sample_writer: Some(sample_writer),
        },
    );
    drop(st);

    // Curated plots are served from the database: register them before
    // answering, outside the write guard (file and database work), so
    // the caller's next layouts read finds them as it would for a
    // configured target.
    let layouts = crate::core::registration::register_layouts(
        &db,
        &id,
        &body.name,
        telemetry_path.as_deref(),
    );

    tracing::info!(
        "Added target: {} ({}:{}), {} layouts",
        body.name,
        body.host,
        body.port,
        layouts.map_or(0, |cfg| cfg.layouts.len())
    );
    record_audit(
        &db,
        &actor.0,
        "add_target",
        Some(&id),
        Some(&format!(
            "name={} host={}:{}",
            body.name, body.host, body.port
        )),
        "ok",
        Some(&addr.ip().to_string()),
    );

    Ok(Json(serde_json::json!({
        "id": id,
        "name": body.name,
        "host": body.host,
        "port": body.port,
    })))
}

pub(crate) async fn remove_target(
    State(state): State<AppState>,
    axum::Extension(actor): axum::Extension<Actor>,
    Path(id): Path<String>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    // Remove under the write guard, then drop it before waiting on the
    // client mutex (an in-flight upload can hold that mutex for a while).
    let (target, db_for_audit) = {
        let mut st = state.write().await;
        let db = st.db.clone();
        let target = st
            .targets
            .remove(&id)
            .ok_or((StatusCode::NOT_FOUND, format!("Target '{}' not found", id)))?;
        (target, db)
    };

    let target_name = target.config.name.clone();

    // Disconnect if connected
    let mut cli = target.client.lock().await;
    cli.disconnect();
    drop(cli);

    // Abort telemetry router and any block polls
    if let Some(h) = target._router_handle {
        h.abort();
    }
    for h in target._poll_handles {
        h.abort();
    }

    tracing::info!("Removed target: {}", id);
    record_audit(
        &db_for_audit,
        &actor.0,
        "remove_target",
        Some(&id),
        Some(&format!("name={}", target_name)),
        "ok",
        Some(&addr.ip().to_string()),
    );
    Ok(Json(serde_json::json!({ "removed": id })))
}

pub(crate) async fn target_registry(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let (client, manifest, db) = {
        let st = state.read().await;
        let target = st
            .targets
            .get(&id)
            .ok_or((StatusCode::NOT_FOUND, format!("Target '{}' not found", id)))?;
        (
            target.client.clone(),
            target.manifest.clone(),
            st.db.clone(),
        )
    };

    // Use app manifest (build artifact) for component registry
    let manifest_components = match manifest {
        Some(m) => m.components.clone(),
        None => {
            return Err((
                StatusCode::NOT_FOUND,
                "No app manifest configured for this target. \
                 Set 'manifest' in config.toml to the path of app_manifest.json."
                    .to_string(),
            ));
        }
    };

    let mut link = client.lock().await;
    let connected = link.is_connected();
    // Reachability probes are an APROTO-family operation. On other
    // protocols a component is reachable when its telemetry is
    // arriving: the vehicle cannot be asked, but it can be heard.
    let mut cli = link.aproto();
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    const HEARD_WITHIN_MS: u64 = 30_000;
    let heard: Vec<(String, u64)> = if connected && cli.is_none() {
        db.query_latest(&id)
            .map(|v| {
                v.into_iter()
                    .map(|s| (s.channel.to_string(), s.timestamp_ms))
                    .collect()
            })
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    let mut components = Vec::new();
    for comp in &manifest_components {
        let uid_clean = comp
            .full_uid
            .trim_start_matches("0x")
            .trim_start_matches("0X");
        let uid = u32::from_str_radix(uid_clean, 16).unwrap_or(0);

        // Probe reachability only if connected
        let reachable = if connected {
            match cli.as_deref_mut() {
                Some(c) => match c.send_command(uid, 0x0000, &[]).await {
                    Ok(r) => r.status == 0,
                    Err(_) => false,
                },
                None => {
                    let prefix = format!("{}.", comp.name);
                    heard.iter().any(|(ch, ts)| {
                        ch.starts_with(&prefix) && now_ms.saturating_sub(*ts) < HEARD_WITHIN_MS
                    })
                }
            }
        } else {
            false
        };

        let display_name = if let Some(idx) = comp.instance_index {
            format!("{} #{}", comp.name, idx)
        } else {
            comp.name.clone()
        };

        components.push(serde_json::json!({
            "fullUid": comp.full_uid,
            "name": display_name,
            "type": comp.comp_type,
            "reachable": reachable,
        }));
    }

    Ok(Json(serde_json::json!({ "components": components })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::*;

    use axum::http::Method;
    use serde_json::json;

    use crate::protocol;

    /// @test The registry lists the manifest's components, an instance
    /// by name and index. Each is unreachable while the link is down
    /// and probed with a no-op once it is up. A target with no manifest
    /// answers 404 saying so.
    #[tokio::test]
    async fn the_registry_lists_manifest_components_and_probes_a_connected_link() {
        let (vehicle, sent) = vehicle_answering(vec![]).await;
        let server = server_for(vehicle);
        let registry = "/api/targets/target-0/registry";

        let (status, body) = server.get(registry).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert!(body.contains("No app manifest"), "{body}");
        let (status, body) = server.get("/api/targets/target-9/registry").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

        let manifest: crate::core::config_manager::AppManifest = serde_json::from_value(json!({
            "application": "demo",
            "components": [
                { "name": "Executive", "fullUid": "0x000000", "type": "EXECUTIVE" },
                { "name": "Motor", "fullUid": "0x00D001", "type": "SW_MODEL", "instanceIndex": 1 }
            ]
        }))
        .unwrap();
        server
            .state
            .write()
            .await
            .targets
            .get_mut("target-0")
            .unwrap()
            .manifest = Some(Arc::new(manifest));
        let components = |reachable: bool| {
            json!({ "components": [
                { "fullUid": "0x000000", "name": "Executive", "type": "EXECUTIVE", "reachable": reachable },
                { "fullUid": "0x00D001", "name": "Motor #1", "type": "SW_MODEL", "reachable": reachable }
            ] })
        };

        let (status, body) = server.get(registry).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(parsed(&body), components(false));
        assert!(sent.lock().unwrap().is_empty(), "a down link was probed");

        let link = server.link("target-0").await;
        link.lock()
            .await
            .connect(&vehicle.ip().to_string(), vehicle.port())
            .await
            .unwrap();
        let (status, body) = server.get(registry).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(parsed(&body), components(true));
        assert_eq!(
            *sent.lock().unwrap(),
            [
                (protocol::aproto::SYS_NOOP, vec![]),
                (protocol::aproto::SYS_NOOP, vec![])
            ]
        );
        link.lock().await.disconnect();
    }

    /// @test A target added at runtime gets an id of its own, is listed
    /// with the default protocol and audited with its name and address;
    /// removing it takes it off the list and is audited too. A target
    /// directory that does not exist is refused and adds nothing, and
    /// removing a target that does not exist answers 404.
    #[tokio::test]
    async fn a_target_is_added_and_removed_at_runtime_and_both_are_audited() {
        let server = Server::new(APEX_TARGET);
        let ids = |body: &str| -> Vec<String> {
            parsed(body)["targets"]
                .as_array()
                .unwrap()
                .iter()
                .map(|t| t["id"].as_str().unwrap().to_string())
                .collect()
        };

        let (status, body) = server
            .post(
                "/api/targets/add",
                json!({ "name": "x", "host": "127.0.0.1", "dir": "/no/such/directory" }),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        let (status, body) = server
            .call(request(
                Method::POST,
                "/api/targets/target-9/remove",
                &[],
                None,
            ))
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert!(server.audit().is_empty());

        let (status, body) = server
            .post(
                "/api/targets/add",
                json!({ "name": "extra", "host": "127.0.0.1", "port": 9100 }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let added = parsed(&body);
        let id = added["id"].as_str().unwrap().to_string();
        assert!(
            id.starts_with("target-") && id.len() == "target-".len() + 8 && id != "target-0",
            "{id}"
        );
        assert_eq!(
            (&added["name"], &added["host"], &added["port"]),
            (&json!("extra"), &json!("127.0.0.1"), &json!(9100))
        );

        let (_, body) = server.get("/api/targets").await;
        assert_eq!(ids(&body), ["target-0".to_string(), id.clone()]);
        let listed = parsed(&body);
        let entry = &listed["targets"][1];
        assert_eq!(
            (
                &entry["name"],
                &entry["port"],
                &entry["connected"],
                &entry["protocol"]
            ),
            (
                &json!("extra"),
                &json!(9100),
                &json!(false),
                &json!("aproto-slip")
            )
        );

        let (status, body) = server
            .call(request(
                Method::POST,
                &format!("/api/targets/{id}/remove"),
                &[],
                None,
            ))
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(parsed(&body), json!({ "removed": id }));
        let (_, body) = server.get("/api/targets").await;
        assert_eq!(ids(&body), ["target-0"]);

        let audit = server.audit();
        let rows: Vec<_> = audit
            .iter()
            .map(|e| {
                (
                    e.action.as_str(),
                    e.target_id.as_deref(),
                    e.detail.as_deref(),
                    e.status.as_str(),
                )
            })
            .collect();
        assert_eq!(
            rows,
            [
                (
                    "add_target",
                    Some(id.as_str()),
                    Some("name=extra host=127.0.0.1:9100"),
                    "ok"
                ),
                ("remove_target", Some(id.as_str()), Some("name=extra"), "ok"),
            ]
        );
    }

    /// @test Connect over HTTP brings the link up and is audited with
    /// the address dialed; asked again it reports the link already up
    /// and audits nothing more. The target list then shows the link
    /// connected. A dial nothing answers is a 502, audited as the
    /// error, and an unknown target a 404 with no audit row.
    #[tokio::test]
    async fn connect_over_http_brings_the_link_up_once_and_is_audited() {
        let (vehicle, _sent) = vehicle_answering(vec![]).await;
        let server = server_for(vehicle);
        let connect = |id: &str| {
            request(
                Method::POST,
                &format!("/api/targets/{id}/connect"),
                &[],
                None,
            )
        };

        let (status, body) = server.call(connect("target-9")).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert!(server.audit().is_empty());

        let (status, body) = server.call(connect("target-0")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            parsed(&body),
            json!({ "status": "connected", "target": "target-0" })
        );
        let (status, body) = server.call(connect("target-0")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            parsed(&body),
            json!({ "status": "already_connected", "target": "target-0" })
        );
        let (_, body) = server.get("/api/targets").await;
        assert_eq!(parsed(&body)["targets"][0]["connected"], true);
        assert_eq!(
            audited(&server),
            [(
                "connect_target".to_string(),
                Some(format!("127.0.0.1:{}", vehicle.port())),
                "ok".to_string()
            )]
        );

        let (status, body) = server
            .call(request(
                Method::POST,
                "/api/targets/target-0/disconnect",
                &[],
                None,
            ))
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (_, body) = server.get("/api/targets").await;
        assert_eq!(parsed(&body)["targets"][0]["connected"], false);

        // A port nothing listens on: bound, read, and closed again.
        let closed = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap()
        };
        let unanswered = server_for(closed);
        let (status, body) = unanswered.call(connect("target-0")).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
        let rows = audited(&unanswered);
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].0, "connect_target");
        assert!(rows[0].2.starts_with("err: Connect failed"), "{rows:?}");
    }
}
