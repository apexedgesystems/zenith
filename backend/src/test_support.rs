//! Fixtures the server tests share: a server over a temporary database,
//! requests, a fake vehicle on loopback, and the configs and readers the
//! route tests use. Compiled for tests only.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{header, Method, StatusCode};
use serde_json::json;
use tempfile::TempDir;
use tokio::sync::{broadcast, Mutex, RwLock};
use tower::ServiceExt;

use crate::config::ServerConfig;
use crate::core::config_manager::{ComponentDict, StructDictionary};
use crate::core::metrics::TargetMetrics;
use crate::core::session::{SessionPolicy, SessionStore};
use crate::core::telemetry::TelemetrySample;
use crate::core::transport::{Protocol, ProtocolLink};
use crate::guards::RateLimiter;
use crate::storage::telemetry_db::{AuditEntry, TelemetryDb};
use crate::{
    build_link, build_router, config, now_ms, protocol, AppState, SharedState, StorageVitals,
    TargetState,
};

/// Where every test request comes from.
pub(crate) const CLIENT: SocketAddr =
    SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 40_000);

/// One apex target. Its link is built and never dialed by these
/// tests, so every request that reaches it is refused "not
/// connected".
pub(crate) const APEX_TARGET: &str = r#"
        [[targets]]
        name = "apex"
        host = "127.0.0.1"
        port = 9
    "#;

/// A server as boot assembles it, over a temporary database: the
/// config is config.toml text, and each `[[targets]]` entry becomes
/// a target under its positional id, its link built but not
/// connected, with the given dictionaries.
pub(crate) struct Server {
    pub(crate) state: AppState,
    pub(crate) db: Arc<TelemetryDb>,
    pub(crate) dir: TempDir,
}

impl Server {
    pub(crate) fn new(config: &str) -> Self {
        Self::with_dicts(config, StructDictionary::default())
    }

    pub(crate) fn with_dicts(config: &str, dicts: StructDictionary) -> Self {
        let config: ServerConfig = toml::from_str(config).unwrap();
        let dir = TempDir::new().unwrap();
        let db = Arc::new(TelemetryDb::open(&dir.path().join("zenith.db")).unwrap());
        let dicts = Arc::new(dicts);
        let targets = config
            .targets
            .iter()
            .enumerate()
            .map(|(i, tc)| (format!("target-{i}"), target_state(tc, &dicts)))
            .collect();
        let sessions = SessionStore::open(
            db.clone(),
            SessionPolicy::from_config(&config.auth),
            now_ms(),
        )
        .unwrap();
        let storage_vitals = StorageVitals {
            cap_bytes: 0,
            tiers: config.storage.tiers,
            fill_bytes_per_min: Default::default(),
            last_size: Default::default(),
            fifo_evicted_samples: Default::default(),
            retention_pruned_samples: Default::default(),
            tiered_source_rows: Default::default(),
            tier_band_rows: Default::default(),
        };
        let state = Arc::new(RwLock::new(SharedState {
            config,
            targets,
            db: db.clone(),
            struct_dicts: Arc::new(StructDictionary::default()),
            rate_limiter: Arc::new(RateLimiter::default()),
            storage_vitals: Arc::new(storage_vitals),
            sessions: Arc::new(sessions),
            stopping: false,
        }));
        Self { state, db, dir }
    }

    /// One request answered in process by the router the server
    /// runs: its status and body text.
    pub(crate) async fn call(&self, request: axum::http::Request<Body>) -> (StatusCode, String) {
        let app = build_router(self.state.clone(), &[], 50).layer(MockConnectInfo(CLIENT));
        let response = app.oneshot(request).await.unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    pub(crate) async fn get(&self, uri: &str) -> (StatusCode, String) {
        self.call(axum::http::Request::get(uri).body(Body::empty()).unwrap())
            .await
    }

    pub(crate) async fn post(&self, uri: &str, body: serde_json::Value) -> (StatusCode, String) {
        self.post_text(uri, &body.to_string()).await
    }

    /// A POST whose body is JSON text as a client writes it.
    pub(crate) async fn post_text(&self, uri: &str, body: &str) -> (StatusCode, String) {
        self.call(
            axum::http::Request::post(uri)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
    }

    /// The audit log, oldest entry first.
    pub(crate) fn audit(&self) -> Vec<AuditEntry> {
        let mut entries = self.db.query_audit(1000, 0).unwrap();
        entries.reverse();
        entries
    }

    pub(crate) async fn link(&self, id: &str) -> Arc<Mutex<ProtocolLink>> {
        self.state.read().await.targets[id].client.clone()
    }
}

/// A request with the given headers and, when there is one, a JSON
/// body.
pub(crate) fn request(
    method: Method,
    uri: &str,
    headers: &[(&str, &str)],
    body: Option<serde_json::Value>,
) -> axum::http::Request<Body> {
    let mut builder = axum::http::Request::builder().method(method).uri(uri);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    match body {
        Some(json) => builder
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json.to_string())),
        None => builder.body(Body::empty()),
    }
    .unwrap()
}

/// One target as boot builds it, its link not connected.
pub(crate) fn target_state(
    tc: &config::TargetSection,
    dicts: &Arc<StructDictionary>,
) -> TargetState {
    let (push_tlm_tx, _) = broadcast::channel(64);
    let (sample_tx, _) = broadcast::channel(64);
    let protocol = Protocol::from_config(&tc.protocol).unwrap();
    let metrics = TargetMetrics::new();
    let mut link = build_link(protocol, push_tlm_tx.clone(), tc, None, None);
    link.set_metrics(metrics.clone());
    TargetState {
        config: tc.clone(),
        connected: link.connected_handle(),
        listening: link.listening_handle(),
        client: Arc::new(Mutex::new(link)),
        metrics,
        push_tlm_tx,
        sample_tx,
        struct_dicts: dicts.clone(),
        manifest: None,
        commands_config: None,
        connect_init: None,
        record_table: None,
        _router_handle: None,
        _poll_handles: Vec::new(),
        sample_writer: None,
    }
}

pub(crate) fn temp_db() -> (TempDir, TelemetryDb) {
    let dir = TempDir::new().unwrap();
    let db = TelemetryDb::open(&dir.path().join("zenith.db")).unwrap();
    (dir, db)
}

pub(crate) fn sample(channel: &str, timestamp_ms: u64, value: f64) -> TelemetrySample {
    TelemetrySample {
        target_id: Arc::from("target-0"),
        timestamp_ms,
        channel: Arc::from(channel),
        value,
        envelope: None,
    }
}

/// Dictionaries with one tunable block: uint8 `level`, bool
/// `enabled` and int16 `trim`, four bytes.
pub(crate) fn tunable_dicts() -> StructDictionary {
    let dict: ComponentDict = serde_json::from_value(json!({
        "component": "Gain",
        "structs": { "GainParams": {
            "category": "TUNABLE_PARAM", "size": 4,
            "fields": [
                { "name": "level", "type": "uint", "offset": 0, "size": 1 },
                { "name": "enabled", "type": "bool", "offset": 1, "size": 1 },
                { "name": "trim", "type": "int", "offset": 2, "size": 2 },
            ],
        }},
    }))
    .unwrap();
    StructDictionary {
        components: HashMap::from([("Gain".to_string(), dict)]),
    }
}

pub(crate) const SECRET: &str = "a-test-secret-of-decent-length";

/// Auth on, one apex target.
pub(crate) fn auth_on() -> String {
    format!(
        r#"
            [auth]
            enabled = true
            secret = "{SECRET}"
            username = "ops"
            {APEX_TARGET}
            "#
    )
}

/// The commands a vehicle was sent: (opcode, payload), in order.
pub(crate) type SentCommands = Arc<std::sync::Mutex<Vec<(u16, Vec<u8>)>>>;

/// A vehicle on loopback for one connection: it answers an INSPECT
/// with `block`, and every other command with SUCCESS, and keeps
/// each command it is sent.
pub(crate) async fn fake_vehicle(block: Vec<u8>) -> (SocketAddr, SentCommands) {
    vehicle_answering(vec![(protocol::aproto::EXEC_INSPECT, block)]).await
}

/// Two apex targets, neither dialed.
pub(crate) const TWO_TARGETS: &str = r#"
        [[targets]]
        name = "apex"
        host = "127.0.0.1"
        port = 9
        [[targets]]
        name = "second"
        host = "127.0.0.1"
        port = 9
    "#;

/// A response body read as JSON.
pub(crate) fn parsed(body: &str) -> serde_json::Value {
    serde_json::from_str(body).unwrap_or_else(|e| panic!("not JSON ({e}): {body}"))
}

/// A stored sample of the given target.
pub(crate) fn sample_of(
    target: &str,
    channel: &str,
    timestamp_ms: u64,
    value: f64,
) -> TelemetrySample {
    TelemetrySample {
        target_id: Arc::from(target),
        ..sample(channel, timestamp_ms, value)
    }
}

/// A vehicle on loopback for one connection: it answers every
/// command with SUCCESS, carrying the extra `extras` gives for its
/// opcode, and keeps each command it is sent.
pub(crate) async fn vehicle_answering(extras: Vec<(u16, Vec<u8>)>) -> (SocketAddr, SentCommands) {
    use protocol::{aproto, slip};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let sent = SentCommands::default();
    let log = sent.clone();
    tokio::spawn(async move {
        let Ok((mut sock, _)) = listener.accept().await else {
            return;
        };
        let mut decoder = slip::Decoder::new();
        let mut buf = [0u8; 65536];
        while let Ok(n @ 1..) = sock.read(&mut buf).await {
            for frame in decoder.feed(&buf[..n]) {
                let Some(cmd) = aproto::parse_packet(&frame) else {
                    continue;
                };
                log.lock()
                    .unwrap()
                    .push((cmd.header.opcode, cmd.payload.clone()));
                let mut ack = Vec::new();
                ack.extend(cmd.header.opcode.to_le_bytes());
                ack.extend(cmd.header.sequence.to_le_bytes());
                ack.extend([0, aproto::STAGE_RESULT, 0, 0]);
                if let Some((_, extra)) = extras.iter().find(|(op, _)| *op == cmd.header.opcode) {
                    ack.extend(extra);
                }
                let mut reply = Vec::new();
                reply.extend(aproto::MAGIC.to_le_bytes());
                reply.extend([aproto::VERSION, aproto::FLAG_RESPONSE]);
                reply.extend(0u32.to_le_bytes());
                reply.extend(aproto::SYS_ACK.to_le_bytes());
                reply.extend(0u16.to_le_bytes());
                reply.extend((ack.len() as u16).to_le_bytes());
                reply.extend(ack);
                if sock.write_all(&slip::encode(&reply)).await.is_err() {
                    return;
                }
            }
        }
    });
    (addr, sent)
}

/// A server whose one apex target is configured to dial `vehicle`.
pub(crate) fn server_for(vehicle: SocketAddr) -> Server {
    Server::new(&format!(
        r#"
            [[targets]]
            name = "apex"
            host = "{}"
            port = {}
            "#,
        vehicle.ip(),
        vehicle.port()
    ))
}

/// The audit log as (action, detail, status), oldest first.
pub(crate) fn audited(server: &Server) -> Vec<(String, Option<String>, String)> {
    server
        .audit()
        .into_iter()
        .map(|e| (e.action, e.detail, e.status))
        .collect()
}
