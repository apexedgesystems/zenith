//! Zenith - Real-time operations interface
//!
//! REST API + WebSocket server for commanding and monitoring Apex CSF applications.
//!
//! This file holds the command line, the server's state and how boot
//! builds it, the router, connect admission and shutdown. The handlers
//! are in `routes/`, one module per responsibility, and the two layers
//! in front of them in `guards.rs`.

// The server runs on the library crate's modules: they compile once, in
// the library, and their tests run in its harness. This import is what
// `crate::config` and the other `crate::` paths below name, and this
// binary's own test harness holds only the tests written in this file and
// in its modules below.
use zenith::{config, core, protocol, storage};

mod guards;
mod routes;
#[cfg(test)]
mod test_support;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use axum::http::StatusCode;
use axum::routing::{delete, get, post};
use axum::{middleware, Router};
use clap::Parser;
use tokio::sync::{broadcast, Mutex, RwLock};
use tower_http::cors::CorsLayer;
use tower_http::trace::TraceLayer;
use tracing_subscriber::EnvFilter;

use crate::config::{FifoStrategy, ServerConfig};
use crate::core::aproto_client::AprotoClient;
use crate::core::config_manager::{parse_num_u32, StructDictionary};
use crate::core::metrics::TargetMetrics;
use crate::core::session::{SessionPolicy, SessionStore};
use crate::core::telemetry;
use crate::core::telemetry::TelemetrySample;
use crate::core::transport::{
    connect_answer, ConnectAnswer, Protocol, ProtocolLink, PushTelemetryPacket,
};
use crate::guards::{auth_middleware, rate_limit_middleware, RateLimiter};
use crate::routes::auth::{
    login, session_refresh, session_sign_in, session_sign_out, session_status, ws_ticket,
};
use crate::routes::commands::{
    get_commands_config, restart_target, send_command, swap_library, target_health, target_inspect,
    target_noop, upload_file,
};
use crate::routes::params::{
    get_params, list_tunable_components, tprm_staged_digest, tprm_verify_staged, update_params,
};
use crate::routes::prefs::{delete_pref, get_pref_value, list_prefs, put_pref};
use crate::routes::storage::{
    delete_target_data, downsample_data, target_storage_stats, telemetry_stats, trim_target_data,
};
use crate::routes::structs::{
    get_struct_detail, get_structs, target_get_struct_detail, target_get_structs,
};
use crate::routes::system::{get_metrics, health, list_audit, server_version};
use crate::routes::targets::{
    add_target, connect_target, disconnect_target, list_targets, remove_target, target_registry,
};
use crate::routes::telemetry::{
    delete_telemetry_layout, export_telemetry_layouts, save_telemetry_layout, telemetry_csv,
    telemetry_history, telemetry_latest, telemetry_layouts, telemetry_ws,
};
use crate::storage::telemetry_db::{DbError, TelemetryDb};

/* ----------------------------- CLI ----------------------------- */

#[derive(Parser)]
#[command(name = "zenith", about = "Real-time operations interface for Apex CSF")]
struct Cli {
    #[arg(short, long, default_value = "config.toml")]
    config: PathBuf,
    #[arg(short, long)]
    port: Option<u16>,
    /// Read a password from stdin, print its argon2 PHC hash for
    /// config.toml's [auth] password_hash, and exit.
    #[arg(long)]
    hash_password: bool,
    /// Ask the server this config describes whether it serves: GET
    /// /api/health from its front door, exit 0 on HTTP 200 and 1
    /// otherwise (the container image's health check).
    #[arg(long, conflicts_with = "hash_password")]
    health_check: bool,
}

/// The `--health-check` exit code. The front door is the server's own
/// listen address (`ServerSection::listen_addr`, from the config after
/// ZENITH_PORT and from `--port`), dialled over the loopback of its
/// family when it is unspecified; connect, write and read each give up
/// after two seconds.
fn health_check(cli: &Cli) -> i32 {
    use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
    use std::net::TcpStream;
    use std::time::Duration;

    let config = match config::load(&cli.config) {
        Ok(cfg) => cfg,
        Err(e) => {
            eprintln!("health check: config refused: {}", e);
            return 1;
        }
    };
    let addr = config::loopback_if_unspecified(config.server.listen_addr(cli.port));
    let limit = Duration::from_secs(2);
    let status_line = TcpStream::connect_timeout(&addr, limit).and_then(|mut stream| {
        stream.set_read_timeout(Some(limit))?;
        stream.set_write_timeout(Some(limit))?;
        stream.write_all(
            b"GET /api/health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )?;
        let mut line = String::new();
        BufReader::new(stream.take(1024)).read_line(&mut line)?;
        Ok(line)
    });
    match status_line {
        Ok(line) if line.starts_with("HTTP/1.") && line.split(' ').nth(1) == Some("200") => 0,
        Ok(line) => {
            eprintln!("health check: {} answered {:?}", addr, line.trim_end());
            1
        }
        Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
            eprintln!("health check: {} gave no answer within {:?}", addr, limit);
            1
        }
        Err(e) => {
            eprintln!("health check: {}: {}", addr, e);
            1
        }
    }
}

/// The password a `--hash-password` stdin line holds: the line as
/// typed, only its line ending removed, since sign-in compares the
/// password exactly as it is sent, edge spaces included. None for an
/// empty or blank line.
fn password_from_line(line: &str) -> Option<&str> {
    let password = line
        .strip_suffix('\n')
        .map_or(line, |l| l.strip_suffix('\r').unwrap_or(l));
    (!password.trim().is_empty()).then_some(password)
}

/// Authenticated principal for audit attribution, inserted by the auth
/// middleware on every request: the token's sub or the browser
/// session's user when auth is on, the anonymous "operator" when it is
/// off.
#[derive(Clone)]
struct Actor(Arc<str>);

/* ----------------------------- App State ----------------------------- */

struct TargetState {
    config: config::TargetSection,
    client: Arc<Mutex<ProtocolLink>>,
    /// Lock-free view of the client's connection flag. Status endpoints
    /// read this instead of locking `client`, which a file transfer can
    /// hold for the duration of an upload.
    connected: Arc<std::sync::atomic::AtomicBool>,
    /// Lock-free view of the link's listening flag: a listening
    /// carrier bound, waiting for its peer or serving it; `connected`
    /// says which (false for dial-out).
    listening: Arc<std::sync::atomic::AtomicBool>,
    /// Pipeline counters shared by the router, DB writer, WebSocket
    /// subscribers, and the client's command accounting.
    metrics: Arc<TargetMetrics>,
    /// Push telemetry raw packets from APROTO reader
    push_tlm_tx: broadcast::Sender<PushTelemetryPacket>,
    /// Decoded telemetry samples for WebSocket subscribers
    sample_tx: broadcast::Sender<TelemetrySample>,
    /// Per-target struct dictionaries (falls back to global)
    struct_dicts: Arc<StructDictionary>,
    /// App manifest (component registry from build artifact)
    manifest: Option<Arc<crate::core::config_manager::AppManifest>>,
    /// Command definitions (quick commands + per-component commands)
    commands_config: Option<Arc<crate::core::config_manager::CommandConfig>>,
    /// Connect-time init sequence (named steps; the link runs it,
    /// this copy names the steps in connect audit records)
    connect_init: Option<Arc<crate::core::config_manager::ConnectInit>>,
    /// Record dictionary (the decode source for record-shaped
    /// telemetry; the link's RecordSpec derives from it)
    record_table: Option<Arc<crate::core::config_manager::RecordTable>>,
    _router_handle: Option<tokio::task::JoinHandle<()>>,
    /// Timed block reads feeding the telemetry stream (config `poll`);
    /// torn down wherever the router is.
    _poll_handles: Vec<tokio::task::JoinHandle<()>>,
    /// The thread writing this target's samples to the database. It
    /// ends once every sender of `sample_tx` is gone, after writing
    /// what it still holds.
    sample_writer: Option<std::thread::JoinHandle<()>>,
}

struct SharedState {
    config: ServerConfig,
    targets: HashMap<String, TargetState>,
    db: Arc<TelemetryDb>,
    struct_dicts: Arc<StructDictionary>,
    /// Per-IP token bucket for command rate limiting. Engaged only when
    /// auth is enabled (so dev mode is unconstrained).
    rate_limiter: Arc<RateLimiter>,
    /// Live storage-pressure numbers shared with /api/telemetry/stats.
    storage_vitals: Arc<StorageVitals>,
    /// Browser sessions. The store has its own lock: callers clone the
    /// Arc under a short guard and use it after dropping the guard.
    sessions: Arc<SessionStore>,
    /// Set by the shutdown snapshot, under the write guard: from then
    /// on no connect is admitted, and a connect that completes is torn
    /// down instead of registering a router or polls.
    stopping: bool,
}

/// Storage pressure measured by the maintenance loop: the configured
/// cap and the net file growth per minute (signed -- FIFO eviction and
/// vacuum legitimately shrink the file). Handlers project time-to-cap
/// from these instead of guessing.
struct StorageVitals {
    cap_bytes: u64,
    /// Retention-ladder config, echoed to the storage panel.
    tiers: crate::config::TiersSection,
    fill_bytes_per_min: std::sync::atomic::AtomicI64,
    /// File size at the previous tick; 0 means "no tick yet", which
    /// suppresses the rate until a real delta exists.
    last_size: std::sync::atomic::AtomicU64,
    /// Cumulative rows removed by the size-cap FIFO since boot.
    fifo_evicted_samples: std::sync::atomic::AtomicU64,
    /// Cumulative rows removed by time-based retention since boot.
    retention_pruned_samples: std::sync::atomic::AtomicU64,
    /// Cumulative source rows the tier ladder has converted to
    /// envelope buckets since boot.
    tiered_source_rows: std::sync::atomic::AtomicU64,
    /// Rows per age band as of the last tick: [full-res window,
    /// mid horizon, older]. Exact once the ladder has converged;
    /// briefly approximate while a backlog is still processing.
    tier_band_rows: [std::sync::atomic::AtomicU64; 3],
}

type AppState = Arc<RwLock<SharedState>>;

/* ----------------------------- Targets: links, artifacts, connect ----------------------------- */

/// Build the link a target's declared protocol asks for.
fn build_link(
    protocol: Protocol,
    push_tlm_tx: broadcast::Sender<PushTelemetryPacket>,
    config: &config::TargetSection,
    connect_init: Option<&crate::core::config_manager::ConnectInit>,
    record_spec: Option<crate::core::stream_link::RecordSpec>,
) -> ProtocolLink {
    match protocol {
        Protocol::AprotoSlip => ProtocolLink::Aproto(AprotoClient::new(push_tlm_tx)),
        Protocol::CcsdsSpp
        | Protocol::SlipCcsdsSpp
        | Protocol::TmCcsdsSpp
        | Protocol::TmCcsdsSppRecords
        | Protocol::RawSlip => {
            use crate::core::stream_link::{PipelineSpec, StreamLink};
            // Boot already validated the carrier (see carrier_from_config
            // at startup); a bad value on the dynamic-add path degrades
            // to TCP with a warning rather than taking the server down.
            let carrier = carrier_from_config(config, protocol).unwrap_or_else(|e| {
                tracing::warn!("[{}] {e}; using tcp carrier", config.name);
                crate::core::stream_link::Carrier::Tcp
            });
            let init = init_steps(connect_init);
            let spec = match protocol {
                Protocol::CcsdsSpp => PipelineSpec::Spp {
                    apid_map: parse_apid_map(config.apid_map.as_ref(), &config.name),
                },
                Protocol::SlipCcsdsSpp => PipelineSpec::SlipSpp {
                    apid_map: parse_apid_map(config.apid_map.as_ref(), &config.name),
                },
                Protocol::TmCcsdsSpp => PipelineSpec::TmSpp {
                    apid_map: parse_apid_map(config.apid_map.as_ref(), &config.name),
                    frame_size: config.tm_frame_size,
                },
                Protocol::TmCcsdsSppRecords => PipelineSpec::TmSppRecords {
                    frame_size: config.tm_frame_size,
                    records: record_spec.expect("boot validated records_config for this protocol"),
                },
                Protocol::RawSlip => PipelineSpec::SlipRaw {
                    uid: config.raw_uid.as_deref().and_then(parse_num_u32),
                },
                Protocol::AprotoSlip => unreachable!("guarded by the outer match"),
            };
            ProtocolLink::Stream(StreamLink::new(protocol, spec, carrier, init, push_tlm_tx))
        }
    }
}

/// The generated artifacts a target's link and decoder use, loaded
/// once. Boot and the runtime add-target path resolve them through
/// this one loader, so an added target names its channels and offers
/// its command catalog as a configured one does. Curated plot layouts
/// are not held here: they live in the database, seeded at
/// registration by `core::registration`.
struct TargetArtifacts {
    dicts: Arc<StructDictionary>,
    manifest: Option<Arc<crate::core::config_manager::AppManifest>>,
    commands_config: Option<Arc<crate::core::config_manager::CommandConfig>>,
    connect_init: Option<Arc<crate::core::config_manager::ConnectInit>>,
    record_table: Option<Arc<crate::core::config_manager::RecordTable>>,
}

/// Load a target's artifacts from wherever its definition points --
/// a target directory by convention, or explicit paths. Display
/// artifacts degrade to warnings (a missing command catalog costs the
/// catalog, not the target); the connect-init sequence is load-bearing,
/// so a broken one is returned as an error for the caller to refuse on.
fn load_target_artifacts(
    tc: &config::TargetSection,
    global_dicts: &Arc<StructDictionary>,
) -> Result<TargetArtifacts, String> {
    let name = tc.name.as_str();

    let dicts = match tc.structs_path() {
        Some(dir) => match StructDictionary::load_dir(std::path::Path::new(&dir)) {
            Ok(d) => {
                tracing::info!(
                    "Loaded per-target struct dicts for {} from {} ({} components)",
                    name,
                    dir,
                    d.components.len()
                );
                for w in d.validate() {
                    tracing::warn!("  struct dict warning [{}]: {}", name, w);
                }
                Arc::new(d)
            }
            Err(e) => {
                tracing::warn!(
                    "Failed to load struct dicts for {}: {}, using global",
                    name,
                    e
                );
                global_dicts.clone()
            }
        },
        None => global_dicts.clone(),
    };

    let manifest = tc.manifest_path().and_then(|path| {
        match crate::core::config_manager::AppManifest::load(std::path::Path::new(&path)) {
            Ok(m) => {
                tracing::info!(
                    "Loaded app manifest for {}: {} ({} components)",
                    name,
                    m.application,
                    m.components.len()
                );
                for w in m.validate() {
                    tracing::warn!("  manifest warning [{}]: {}", name, w);
                }
                Some(Arc::new(m))
            }
            Err(e) => {
                tracing::warn!("Failed to load manifest for {}: {}", name, e);
                None
            }
        }
    });

    let commands_config =
        tc.commands_path().and_then(
            |path| match crate::core::config_manager::CommandConfig::load(std::path::Path::new(
                &path,
            )) {
                Ok(cc) => {
                    tracing::info!(
                        "Loaded command config for {}: {} quick commands, {} components",
                        name,
                        cc.quick_commands.len(),
                        cc.components.len()
                    );
                    Some(Arc::new(cc))
                }
                Err(e) => {
                    tracing::warn!("Failed to load command config for {}: {}", name, e);
                    None
                }
            },
        );

    // Load-bearing: a broken init sequence means every connect comes
    // up half-armed, so the caller refuses rather than degrading.
    let connect_init = match tc.connect_init_path() {
        Some(path) => {
            let ci = crate::core::config_manager::ConnectInit::load(std::path::Path::new(&path))
                .map_err(|e| format!("connect_init: {}", e))?;
            tracing::info!(
                "Loaded connect init for {}: {} step(s): {}",
                name,
                ci.on_connect.len(),
                ci.step_names()
            );
            Some(Arc::new(ci))
        }
        None => None,
    };

    // Load-bearing as well: a record table that fails to parse would
    // leave a record-stream target decoding nothing by name.
    let record_table = match tc.records_path() {
        Some(path) => {
            let table = crate::core::config_manager::RecordTable::load(std::path::Path::new(&path))
                .map_err(|e| format!("records: {}", e))?;
            tracing::info!(
                "Loaded record dictionary for {}: {} channels",
                name,
                table.records.len()
            );
            Some(Arc::new(table))
        }
        None => None,
    };

    Ok(TargetArtifacts {
        dicts,
        manifest,
        commands_config,
        connect_init,
        record_table,
    })
}

/// Resolve a target's carrier declaration against its protocol.
/// Errors are boot refusals: a misspelled carrier or a UDP listener
/// with no port must never silently become a link that hears nothing.
fn carrier_from_config(
    config: &config::TargetSection,
    protocol: Protocol,
) -> Result<crate::core::stream_link::Carrier, String> {
    use crate::core::stream_link::Carrier;
    match config.carrier.as_str() {
        "tcp" => Ok(Carrier::Tcp),
        "udp" | "tcp-listen" => {
            if protocol == Protocol::AprotoSlip {
                return Err(format!(
                    "carrier '{}' is not supported for aproto-slip (TCP-dial only)",
                    config.carrier
                ));
            }
            match config.listen_port {
                Some(port) if config.carrier == "udp" => Ok(Carrier::Udp { listen_port: port }),
                Some(port) => Ok(Carrier::TcpListen { listen_port: port }),
                None => Err(format!(
                    "carrier '{}' requires listen_port (the local port \
                     the target sends or dials to)",
                    config.carrier
                )),
            }
        }
        other => Err(format!(
            "unknown carrier '{}' (supported: tcp, udp, tcp-listen)",
            other
        )),
    }
}

/// A loaded record table as the engine consumes it: numeric
/// addresses parsed, ids mapped to (value size, uid).
fn record_spec_from_table(
    table: &crate::core::config_manager::RecordTable,
) -> crate::core::stream_link::RecordSpec {
    crate::core::stream_link::RecordSpec {
        record_apid: parse_num_u32(&table.record_apid).unwrap_or(0) as u16,
        packet_prefix: table.packet_prefix,
        id_offset: table.id_offset,
        id_size: table.id_size,
        header_size: table.header_size,
        by_id: table.records.iter().map(|r| (r.id, r.size)).collect(),
        skip_apids: table
            .skip_apids
            .iter()
            .filter_map(|a| parse_num_u32(a).map(|v| v as u16))
            .collect(),
        skip_by_id: table
            .skip
            .iter()
            .map(|s| (s.id, s.layout.clone()))
            .collect(),
    }
}

/// The link-layer init sequence from a target's loaded
/// on_connect.json (validated at load; names travel for logs and
/// audit).
fn init_steps(
    connect_init: Option<&crate::core::config_manager::ConnectInit>,
) -> Vec<crate::core::stream_link::InitStep> {
    connect_init
        .map(|ci| {
            ci.steps()
                .into_iter()
                .map(
                    |(name, delay_ms, bytes)| crate::core::stream_link::InitStep {
                        name,
                        delay_ms,
                        bytes,
                    },
                )
                .collect()
        })
        .unwrap_or_default()
}

/// Parse the config's APID routing table. Bad entries are skipped
/// with a warning naming them; an SPP target with an empty map boots
/// (valid: watch nothing yet) but says so.
fn parse_apid_map(
    raw: Option<&std::collections::HashMap<String, String>>,
    target_name: &str,
) -> std::collections::HashMap<u16, u32> {
    let mut out = std::collections::HashMap::new();
    for (k, v) in raw.into_iter().flatten() {
        match (parse_num_u32(k), parse_num_u32(v)) {
            (Some(apid), Some(uid)) if apid <= 0x7FF => {
                out.insert(apid as u16, uid);
            }
            _ => tracing::warn!(
                "[{}] apid_map entry '{}' = '{}' is not a valid APID/fullUid pair; skipped",
                target_name,
                k,
                v
            ),
        }
    }
    if out.is_empty() {
        tracing::warn!(
            "[{}] SPP target has no APID mappings; telemetry will be dropped until apid_map is configured",
            target_name
        );
    }
    out
}

/// A component uid in a route path: hex digits, with or without a "0x"
/// prefix. The console writes a manifest fullUid there without its
/// prefix ("00D000"); request bodies use the 0x-or-decimal convention
/// instead (`parse_num_u32`).
fn path_uid(uid: &str) -> Result<u32, (StatusCode, String)> {
    let digits = uid
        .strip_prefix("0x")
        .or_else(|| uid.strip_prefix("0X"))
        .unwrap_or(uid);
    u32::from_str_radix(digits, 16)
        .map_err(|_| (StatusCode::BAD_REQUEST, format!("Invalid fullUid: {}", uid)))
}

/// Snapshot a target's client handle and the audit DB under a short
/// read guard. Callers do target I/O only AFTER this returns: tokio's
/// RwLock is writer-preferring, so a guard held across an APROTO round
/// trip (worst case a multi-thousand-RTT file upload) parks the next
/// writer and stalls every request behind it.
async fn target_client(
    state: &AppState,
    id: &str,
) -> Result<(Arc<Mutex<ProtocolLink>>, Arc<TelemetryDb>), (StatusCode, String)> {
    let st = state.read().await;
    let target = st
        .targets
        .get(id)
        .ok_or((StatusCode::NOT_FOUND, format!("Target '{}' not found", id)))?;
    Ok((target.client.clone(), st.db.clone()))
}

/// Connect a target's client and attach its telemetry router when the
/// call brings the link up. The answer is `connect_answer`'s, from the
/// link's state word before the call and what the call left: the
/// link's state when connect returns, so it is true when given, and a
/// 502 only if the link is already down again by then. An arm step
/// that fails after the answer takes the link down after a 200;
/// /api/targets has the settled state. Once shutdown has begun, no
/// connect is admitted, and one that completes afterwards is torn down
/// and refused (503) instead of registering a router or polls. A
/// caller that waited for the link checks again once it holds it,
/// so it never begins bring-up after shutdown began.
///
/// The state check and the connect run under the client mutex (not
/// the state guard): a concurrent connect serializes on the mutex and
/// finds the link already up. The completion is decided under the
/// state's write guard, which the shutdown snapshot takes too, with the
/// link still held; the link is held while the guard is awaited, never
/// the reverse, so reads stay responsive.
async fn do_connect_target(
    state: &AppState,
    id: &str,
) -> Result<ConnectAnswer, (StatusCode, String)> {
    let (client, host, port) = {
        let st = state.read().await;
        let target = st
            .targets
            .get(id)
            .ok_or((StatusCode::NOT_FOUND, format!("Target '{}' not found", id)))?;
        if st.stopping {
            return Ok(ConnectAnswer::Refused);
        }
        (
            target.client.clone(),
            target.config.host.clone(),
            target.config.port,
        )
    };

    let mut cli = client.lock().await;
    // A caller that waited here for the link, behind another connect,
    // passed the entry check before shutdown may have begun: look
    // again, under a short guard released before any bring-up.
    let stopping = state.read().await.stopping;
    if stopping {
        return Ok(ConnectAnswer::Refused);
    }
    // Up from our side (a live session, or a listener waiting for one):
    // nothing to bring up and no router to replace, and the state stays
    // what it was.
    let state_before = cli.state_word();
    if state_before.is_some() {
        return Ok(connect_answer(state_before, Ok(state_before), false));
    }
    let after = cli
        .connect(&host, port)
        .await
        .map(|()| cli.state_word())
        .map_err(|e| e.to_string());

    // Either this lands before the shutdown snapshot, which then stops
    // the router and polls attached here and disconnects the link, or it
    // sees shutdown begun and leaves nothing behind.
    let mut st = state.write().await;
    let answer = connect_answer(state_before, after, st.stopping);
    match answer {
        ConnectAnswer::Refused => {
            if cli.state_word().is_some() {
                cli.disconnect();
            }
        }
        ConnectAnswer::BroughtUp(_) => {
            // Replacing the handle aborts any previous router so a
            // reconnect can't leave two subscribers decoding the same
            // push stream.
            if let Some(target) = st.targets.get_mut(id) {
                let push_rx = target.push_tlm_tx.subscribe();
                let handle = telemetry::spawn_router(
                    id.to_string(),
                    push_rx,
                    target.sample_tx.clone(),
                    target.struct_dicts.clone(),
                    target.manifest.clone(),
                    target.record_table.clone(),
                    target.metrics.clone(),
                );
                if let Some(old) = target._router_handle.replace(handle) {
                    old.abort();
                }
                for h in target._poll_handles.drain(..) {
                    h.abort();
                }
                target._poll_handles = crate::core::poll::spawn_polls(
                    &target.config.poll,
                    target.client.clone(),
                    target.push_tlm_tx.clone(),
                );
            }
        }
        _ => {}
    }
    Ok(answer)
}

/* ----------------------------- Helpers the routes share ----------------------------- */

/// Run a blocking TelemetryDb operation on tokio's blocking pool.
/// Range scans, CSV export, downsample, and trims touch disk for
/// milliseconds (and a contended writer can hold SQLite's busy
/// timeout for seconds); run inline they would stall the async
/// worker that serves every other request in the meantime.
async fn db_blocking<T, F>(db: Arc<TelemetryDb>, f: F) -> Result<T, (StatusCode, String)>
where
    T: Send + 'static,
    F: FnOnce(&TelemetryDb) -> Result<T, crate::storage::telemetry_db::DbError> + Send + 'static,
{
    tokio::task::spawn_blocking(move || f(&db))
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("blocking task: {e}"),
            )
        })?
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("{e}")))
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Best-effort audit logger. Errors are logged but don't propagate -- an
/// audit failure must not block the operator action.
fn record_audit(
    db: &Arc<TelemetryDb>,
    actor: &str,
    action: &str,
    target_id: Option<&str>,
    detail: Option<&str>,
    status: &str,
    source_ip: Option<&str>,
) {
    if let Err(e) = db.log_audit(actor, action, target_id, detail, status, source_ip) {
        tracing::warn!("audit log write failed: {}", e);
    }
}

/* ----------------------------- Server ----------------------------- */

fn build_router(state: AppState, cors_origins: &[String], upload_max_mb: u32) -> Router {
    // Same-origin only unless origins are explicitly configured:
    // zenith serves its own frontend, and a permissive policy would
    // let any site drive a stolen token against an API that can
    // restart executives and write target filesystems.
    let cors = if cors_origins.is_empty() {
        CorsLayer::new()
    } else {
        let origins: Vec<axum::http::HeaderValue> =
            cors_origins.iter().filter_map(|o| o.parse().ok()).collect();
        CorsLayer::new()
            .allow_origin(origins)
            .allow_methods(tower_http::cors::Any)
            .allow_headers(tower_http::cors::Any)
    };

    let api = Router::new()
        .route("/health", get(health))
        .route("/version", get(server_version))
        .route("/targets", get(list_targets))
        .route("/targets/{id}/connect", post(connect_target))
        .route("/targets/{id}/disconnect", post(disconnect_target))
        .route("/targets/{id}/noop", post(target_noop))
        .route("/targets/{id}/health", get(target_health))
        .route("/targets/{id}/inspect/{uid}", get(target_inspect))
        .route("/targets/{id}/command", post(send_command))
        .route("/targets/{id}/upload", post(upload_file))
        .route("/targets/{id}/restart", post(restart_target))
        .route("/targets/{id}/components/{uid}/library", post(swap_library))
        .route("/targets/{id}/commands", get(get_commands_config))
        .route("/targets/{id}/params", get(list_tunable_components))
        .route("/targets/{id}/params/{uid}", get(get_params))
        .route("/targets/{id}/params/{uid}/update", post(update_params))
        .route(
            "/targets/{id}/params/{uid}/verify",
            post(tprm_verify_staged),
        )
        .route("/targets/{id}/tprm/staged", get(tprm_staged_digest))
        .route("/prefs/{scope}/{kind}", get(list_prefs))
        .route(
            "/prefs/{scope}/{kind}/{name}",
            get(get_pref_value).put(put_pref).delete(delete_pref),
        )
        .route("/targets/{id}/registry", get(target_registry))
        .route("/targets/{id}/telemetry/live", get(telemetry_ws))
        .route("/targets/{id}/telemetry/history", get(telemetry_history))
        .route("/targets/{id}/telemetry/latest", get(telemetry_latest))
        .route("/targets/{id}/telemetry/layouts", get(telemetry_layouts))
        .route(
            "/targets/{id}/telemetry/layouts/save",
            post(save_telemetry_layout),
        )
        .route(
            "/targets/{id}/telemetry/layouts/{layout_id}",
            delete(delete_telemetry_layout),
        )
        .route(
            "/targets/{id}/telemetry/layouts/export",
            get(export_telemetry_layouts),
        )
        .route("/targets/{id}/telemetry/csv", get(telemetry_csv))
        .route("/targets/{id}/storage", get(target_storage_stats))
        .route("/targets/{id}/storage/delete", post(delete_target_data))
        .route("/targets/{id}/storage/trim", post(trim_target_data))
        .route("/targets/add", post(add_target))
        .route("/targets/{id}/remove", post(remove_target))
        .route("/telemetry/stats", get(telemetry_stats))
        .route("/telemetry/downsample", post(downsample_data))
        .route("/structs", get(get_structs))
        .route("/structs/{component}", get(get_struct_detail))
        .route("/targets/{id}/structs", get(target_get_structs))
        .route(
            "/targets/{id}/structs/{component}",
            get(target_get_struct_detail),
        )
        .route("/audit", get(list_audit))
        .route("/metrics", get(get_metrics))
        .route("/auth/login", post(login))
        .route("/auth/ws-ticket", post(ws_ticket))
        .route(
            "/auth/session",
            get(session_status)
                .post(session_sign_in)
                .delete(session_sign_out),
        )
        .route("/auth/session/refresh", post(session_refresh));

    let static_dir = if std::path::Path::new("/usr/local/share/zenith/static/index.html").exists() {
        "/usr/local/share/zenith/static"
    } else {
        "./frontend/dist"
    };

    // Wrap /api with auth + rate-limit middleware. Both are no-ops when
    // auth.enabled = false (the default), so dev mode is unaffected.
    let api = api
        .layer(middleware::from_fn_with_state(
            state.clone(),
            rate_limit_middleware,
        ))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth_middleware,
        ));

    Router::new()
        .nest("/api", api)
        .fallback_service(tower_http::services::ServeDir::new(static_dir).fallback(
            tower_http::services::ServeFile::new(format!("{}/index.html", static_dir)),
        ))
        // Body ceiling: the configured upload cap plus base64+JSON
        // overhead. axum's 2 MB default silently made any library
        // upload near the documented cap impossible; the handler-level
        // decoded-size cap stays as the precise gate.
        .layer(axum::extract::DefaultBodyLimit::max(
            upload_max_mb as usize * 1024 * 1024 * 3 / 2,
        ))
        .layer(cors)
        // Span carries method + path only: query strings are excluded
        // deliberately (a socket ticket rides the ?ticket= query
        // parameter, which must never reach the request logs).
        .layer(TraceLayer::new_for_http().make_span_with(
            |req: &axum::http::Request<axum::body::Body>| {
                tracing::info_span!("http", method = %req.method(), path = %req.uri().path())
            },
        ))
        .with_state(state)
}

/// Per-target sample writer: subscribes to the target's decoded-sample
/// broadcast and batches rows into insert_batch. A failed batch is
/// dropped, but never silently: failures log at error level
/// (rate-limited) and recovery logs how many batches were lost.
fn spawn_sample_writer(
    target_id: String,
    db: Arc<TelemetryDb>,
    mut rx: broadcast::Receiver<TelemetrySample>,
    metrics: Arc<TargetMetrics>,
) -> std::thread::JoinHandle<()> {
    use std::sync::atomic::Ordering;

    fn flush(
        db: &TelemetryDb,
        target_id: &str,
        batch: &mut Vec<TelemetrySample>,
        metrics: &TargetMetrics,
        failed_batches: &mut u64,
        last_err_log: &mut Option<std::time::Instant>,
    ) {
        // One error line per interval, not one per failed batch: at
        // ingest rates a wedged DB would otherwise flood the log.
        const ERR_LOG_EVERY: std::time::Duration = std::time::Duration::from_secs(30);

        if batch.is_empty() {
            return;
        }
        match db.insert_batch(batch) {
            Ok(()) => {
                metrics
                    .db_written_samples
                    .fetch_add(batch.len() as u64, Ordering::Relaxed);
                if *failed_batches > 0 {
                    tracing::warn!(
                        "[{}] telemetry writes recovered; {} batches dropped during the outage",
                        target_id,
                        failed_batches
                    );
                    *failed_batches = 0;
                    *last_err_log = None;
                }
            }
            Err(e) => {
                *failed_batches += 1;
                metrics.db_write_failures.fetch_add(1, Ordering::Relaxed);
                metrics
                    .db_failed_samples
                    .fetch_add(batch.len() as u64, Ordering::Relaxed);
                if last_err_log.is_none_or(|t| t.elapsed() >= ERR_LOG_EVERY) {
                    tracing::error!(
                        "[{}] telemetry batch insert failed ({} failed batches so far): {}",
                        target_id,
                        failed_batches,
                        e
                    );
                    *last_err_log = Some(std::time::Instant::now());
                }
            }
        }
        batch.clear();
    }

    // A dedicated OS thread, not a tokio task: every iteration ends in
    // a blocking SQLite write, and a contended writer (FIFO delete,
    // vacuum, checkpoint) can hold it for the full busy_timeout. On a
    // runtime worker that would stall unrelated request handling; on
    // its own thread it stalls nothing but this target's ingest.
    std::thread::spawn(move || {
        const LAG_WARN_EVERY: std::time::Duration = std::time::Duration::from_secs(30);
        let mut batch: Vec<TelemetrySample> = Vec::with_capacity(64);
        let mut failed_batches: u64 = 0;
        let mut last_err_log: Option<std::time::Instant> = None;
        let mut last_lag_warn: Option<std::time::Instant> = None;
        loop {
            match rx.blocking_recv() {
                Ok(sample) => {
                    batch.push(sample);
                    // Flush in batches of 50 or when channel is empty
                    if batch.len() >= 50 {
                        flush(
                            &db,
                            &target_id,
                            &mut batch,
                            &metrics,
                            &mut failed_batches,
                            &mut last_err_log,
                        );
                    }
                }
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    metrics.db_writer_lag_drops.fetch_add(n, Ordering::Relaxed);
                    if last_lag_warn.is_none_or(|t| t.elapsed() >= LAG_WARN_EVERY) {
                        tracing::warn!(
                            "[{}] DB writer lagged, {} samples dropped ({} total)",
                            target_id,
                            n,
                            metrics.db_writer_lag_drops.load(Ordering::Relaxed)
                        );
                        last_lag_warn = Some(std::time::Instant::now());
                    }
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }

            // Also flush if no more pending and batch has data
            if !batch.is_empty() && rx.is_empty() {
                flush(
                    &db,
                    &target_id,
                    &mut batch,
                    &metrics,
                    &mut failed_batches,
                    &mut last_err_log,
                );
            }
        }

        // Flush any remaining samples on channel close
        flush(
            &db,
            &target_id,
            &mut batch,
            &metrics,
            &mut failed_batches,
            &mut last_err_log,
        );
    })
}

/// How long shutdown waits, in all, for the sample writers to write what
/// they hold: one budget shared by every target's writer, so the rest of
/// the shutdown fits the container's stop timeout (10 s). A writer can
/// outlast it: each batch it holds may wait out SQLite's busy timeout
/// (5 s) on a busy database.
const SAMPLE_WRITER_FLUSH_LIMIT: std::time::Duration = std::time::Duration::from_secs(5);

/// How often shutdown looks for sample writers that have finished.
const SAMPLE_WRITER_POLL: std::time::Duration = std::time::Duration::from_millis(10);

/// Take every target down at the stop signal: close connections, then
/// give the sample writers `writer_budget` to write what they hold. The
/// write guard covers only what needs it (closing connect admission,
/// stopping the routers and polls, closing each target's sample channel,
/// collecting each link and writer); it is dropped before waiting on any
/// link mutex, which a connect in its dial or an upload can hold for
/// seconds while every request needs the state's guard. A connect that
/// completes after this sees `stopping` and tears its link down.
///
/// Each writer is an OS thread, watched until it finishes or the budget
/// runs out, and joined only once finished. One still running then is
/// detached with a warning: joining it on the blocking pool would hold
/// the runtime's teardown, which waits for every blocking task it
/// started, past any budget.
async fn shut_down_targets(state: &AppState, writer_budget: std::time::Duration) {
    let mut links = Vec::new();
    let mut routers = Vec::new();
    let mut writers = Vec::new();
    {
        let mut st = state.write().await;
        st.stopping = true;
        for (id, target) in st.targets.iter_mut() {
            if let Some(h) = target._router_handle.take() {
                h.abort();
                routers.push(h);
            }
            for h in target._poll_handles.drain(..) {
                h.abort();
            }
            // A writer ends once every sender of its channel is gone:
            // this one, replaced here, and the router's, which goes with
            // the router.
            target.sample_tx = broadcast::channel(1).0;
            writers.extend(target.sample_writer.take());
            links.push((id.clone(), target.client.clone()));
        }
    }
    for (id, client) in links {
        // Up from our side, peer or no peer: a listening link's
        // socket and tasks end here too.
        let mut cli = client.lock().await;
        if cli.state_word().is_some() {
            cli.disconnect();
            tracing::info!("Disconnected target {} during shutdown", id);
        }
    }
    for router in routers {
        let _ = router.await;
    }
    let deadline = tokio::time::Instant::now() + writer_budget;
    while writers.iter().any(|w| !w.is_finished()) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep_until(deadline.min(tokio::time::Instant::now() + SAMPLE_WRITER_POLL))
            .await;
    }
    let (finished, running): (Vec<_>, Vec<_>) = writers.into_iter().partition(|w| w.is_finished());
    for writer in finished {
        // Its function has returned, so the join is immediate.
        let _ = writer.join();
    }
    if !running.is_empty() {
        tracing::warn!(
            "{} sample writer(s) still writing after {:?}; their last samples may be lost",
            running.len(),
            writer_budget
        );
    }
}

/// Time-based retention, the maintenance loop's safety net under the
/// size cap: telemetry older than `retention_hours` goes, with its
/// latest values. 0 keeps telemetry forever, as `audit_retention_days
/// = 0` keeps the audit log. User layouts beyond each target's newest
/// 100 go either way. Returns the samples deleted.
fn prune_telemetry(db: &TelemetryDb, retention_hours: u32) -> Result<usize, DbError> {
    db.prune((retention_hours > 0).then(|| u64::from(retention_hours) * 3_600_000))
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();

    if cli.hash_password {
        let mut line = String::new();
        eprintln!("Password (echoed):");
        let password = match std::io::stdin().read_line(&mut line) {
            Ok(_) => password_from_line(&line),
            Err(_) => None,
        };
        let Some(password) = password else {
            eprintln!("no password read from stdin");
            std::process::exit(1);
        };
        match crate::core::auth::hash_password(password) {
            Ok(hash) => {
                println!("{}", hash);
                std::process::exit(0);
            }
            Err(e) => {
                eprintln!("hash failed: {}", e);
                std::process::exit(1);
            }
        }
    }

    if cli.health_check {
        std::process::exit(health_check(&cli));
    }

    // A config that cannot be read or parsed refuses boot. The
    // alternative, a default server with no targets and auth off,
    // answers health checks and looks fine while serving nothing.
    let config = match config::load(&cli.config) {
        Ok(cfg) => cfg,
        Err(e) => {
            tracing::error!("config refused: {}", e);
            std::process::exit(1);
        }
    };

    // Refuse to boot with unusable auth: a default signing secret or a
    // missing password hash while auth is enabled is a misconfiguration
    // that must fail loudly at startup, not quietly at first login.
    let auth_errors = crate::core::auth::boot_errors(&config.auth);
    if !auth_errors.is_empty() {
        for e in &auth_errors {
            tracing::error!("auth misconfiguration: {}", e);
        }
        std::process::exit(1);
    }

    // The configured bind host and port, --port over the port; the
    // health check dials the same address (ServerSection::listen_addr).
    let addr = config.server.listen_addr(cli.port);

    // Load global struct dictionaries (fallback for targets without their own)
    let global_dicts = if let Some(ref dir) = config.storage.structs_dir {
        let path = std::path::PathBuf::from(dir);
        match StructDictionary::load_dir(&path) {
            Ok(dicts) => Arc::new(dicts),
            Err(e) => {
                tracing::warn!("Failed to load struct dicts from {}: {}", dir, e);
                Arc::new(StructDictionary::default())
            }
        }
    } else {
        tracing::info!("No structs_dir configured, struct dictionaries not loaded");
        Arc::new(StructDictionary::default())
    };

    // A target path the server cannot read for want of permission would
    // otherwise read as absent: refuse, naming the path and the error.
    if let Some((name, path, e)) = config::unreadable_target_path(&config.targets) {
        eprintln!(
            "FATAL: target '{}': cannot read '{}': {}",
            name,
            path.display(),
            e
        );
        std::process::exit(1);
    }

    // A mistyped target directory would otherwise produce a silently
    // featureless target: connected, decoding nothing by name.
    if let Some((name, dir)) = config::missing_target_dir(&config.targets) {
        eprintln!("FATAL: target '{}': dir '{}' is not a directory", name, dir);
        std::process::exit(1);
    }

    if let Some((name, reason)) = config::invalid_poll(&config.targets) {
        eprintln!("FATAL: target '{}': {}", name, reason);
        std::process::exit(1);
    }

    // Cross-target definition check: two targets binding one local
    // listen port cannot both hear their telemetry, and the loser
    // would only find out at connect time. Boot refusal instead.
    if let Some((port, first, second)) = config::duplicate_listen_port(&config.targets) {
        eprintln!(
            "FATAL: targets '{}' and '{}' both declare listen_port {}; \
             distinct targets cannot share a local listen port",
            first, second, port
        );
        std::process::exit(1);
    }

    // Initialize targets with per-target or global struct dicts
    let mut targets = HashMap::new();
    for (i, tc) in config.targets.iter().enumerate() {
        let id = format!("target-{}", i);
        let (push_tlm_tx, _) = broadcast::channel::<PushTelemetryPacket>(4096);
        let (sample_tx, _) = broadcast::channel::<TelemetrySample>(4096);

        // Every generated artifact this target has, from its
        // directory or its explicit paths. One loader, shared with the
        // runtime add-target path, so an aproto-slip target added to a
        // running zenith finds its artifacts as one declared here does.
        let artifacts = load_target_artifacts(tc, &global_dicts).unwrap_or_else(|e| {
            eprintln!("FATAL: target '{}': {}", tc.name, e);
            std::process::exit(1);
        });
        let target_dicts = artifacts.dicts;
        let manifest = artifacts.manifest;
        let commands_config = artifacts.commands_config;
        let connect_init = artifacts.connect_init;
        let record_table = artifacts.record_table;

        let metrics = TargetMetrics::new();
        // Boot refusal on an unknown protocol: a typo in config.toml
        // must never silently become the default transport.
        let protocol = Protocol::from_config(&tc.protocol).unwrap_or_else(|e| {
            eprintln!("FATAL: target '{}': {}", tc.name, e);
            std::process::exit(1);
        });
        // Same refusal discipline for the carrier axis: a typo or a
        // portless UDP listener is a config bug, not a degraded mode.
        if let Err(e) = carrier_from_config(tc, protocol) {
            eprintln!("FATAL: target '{}': {}", tc.name, e);
            std::process::exit(1);
        }
        if let Some(e) = config::invalid_tm_frame_size(tc) {
            eprintln!("FATAL: target '{}': {}", tc.name, e);
            std::process::exit(1);
        }
        if let Some(e) = config::retired_key(tc) {
            eprintln!("FATAL: target '{}': {}", tc.name, e);
            std::process::exit(1);
        }
        if let Err(e) = tc.health_checks() {
            eprintln!("FATAL: target '{}': {}", tc.name, e);
            std::process::exit(1);
        }
        // Connect-time init sequence: stream links only, for now.
        // The APROTO family's connect-time behavior belongs to its
        // command machine (catalog-named commands with real ACK
        // handling), not raw bytes injected under it -- until that
        // exists, declaring the file there must refuse rather than
        // load-log-audit a sequence that never gets sent.
        if protocol == Protocol::AprotoSlip && connect_init.is_some() {
            eprintln!(
                "FATAL: target '{}': connect_init is not supported on aproto-slip \
                 (stream protocols only; the aproto command path owns connect-time behavior)",
                tc.name
            );
            std::process::exit(1);
        }
        // Record-stage protocols need their generated table; a
        // missing one is a definition bug -> boot refusal (a broken
        // one already refused in the loader).
        if protocol == Protocol::TmCcsdsSppRecords && record_table.is_none() {
            eprintln!(
                "FATAL: target '{}': protocol '{}' requires records.json in the target \
                 directory (or records_config)",
                tc.name, tc.protocol
            );
            std::process::exit(1);
        }
        let record_spec = record_table.as_ref().map(|t| record_spec_from_table(t));
        let mut new_client = build_link(
            protocol,
            push_tlm_tx.clone(),
            tc,
            connect_init.as_deref(),
            record_spec,
        );
        new_client.set_metrics(metrics.clone());
        let connected = new_client.connected_handle();
        let listening = new_client.listening_handle();
        targets.insert(
            id,
            TargetState {
                config: tc.clone(),
                client: Arc::new(Mutex::new(new_client)),
                connected,
                listening,
                metrics,
                push_tlm_tx,
                sample_tx,
                struct_dicts: target_dicts,
                manifest,
                commands_config,
                connect_init,
                record_table,
                _router_handle: None,
                _poll_handles: Vec::new(),
                sample_writer: None,
            },
        );
    }

    // Open telemetry database
    // Resolve to an absolute path before opening so the startup log
    // states unambiguously where the DB lives -- a relative config path
    // resolves against the process working directory, which in the
    // container is not the persistent volume.
    let db_path = std::path::absolute(std::path::PathBuf::from(&config.storage.path))
        .unwrap_or_else(|_| std::path::PathBuf::from(&config.storage.path));
    let db = match TelemetryDb::open(&db_path) {
        Ok(db) => Arc::new(db),
        Err(e) => {
            tracing::error!(
                "Failed to open telemetry database at {}: {}",
                db_path.display(),
                e
            );
            std::process::exit(1);
        }
    };

    // Spawn background writer: subscribes to each target's sample_tx and writes to DB.
    // Each writer flushes remaining samples when the broadcast channel closes;
    // shutdown closes the channels and waits for the writers (shut_down_targets).
    for (id, target) in targets.iter_mut() {
        target.sample_writer = Some(spawn_sample_writer(
            id.clone(),
            db.clone(),
            target.sample_tx.subscribe(),
            target.metrics.clone(),
        ));
    }

    // Spawn periodic maintenance (every 60 seconds)
    // - Measure net fill rate for storage vitals
    // - Size-based FIFO when the DB exceeds its cap (fair waterline
    //   across targets by default; see storage.fifo_strategy)
    // - Prune samples older than retention (retention_hours = 0 keeps
    //   them all)
    // - Prune audit rows beyond their retention
    // - Clean up stale telemetry_latest entries and old user layouts
    // - WAL checkpoint after large deletions
    // Downsampling is operator-triggered only (POST /api/telemetry/
    // downsample); nothing here rewrites history automatically.
    let db_maint = db.clone();
    let max_db_mb = config
        .storage
        .max_db_size_mb
        .unwrap_or(2048)
        .clamp(256, 102_400); // 256MB min, 100GB max
    let max_db_bytes: u64 = max_db_mb as u64 * 1024 * 1024;
    tracing::info!(
        "Storage limits: max_db_size={}MB, retention={}",
        max_db_mb,
        match config.storage.retention_hours {
            0 => "forever".to_string(),
            hours => format!("{hours}h"),
        }
    );
    if let Some(warning) = config::coarse_tier_stays_empty(&config.storage) {
        tracing::warn!("{warning}");
    }
    let retention_hours = config.storage.retention_hours;
    let audit_retention_days = config.storage.audit_retention_days;
    let fifo_strategy = config.storage.fifo_strategy;
    let storage_vitals = Arc::new(StorageVitals {
        cap_bytes: max_db_bytes,
        tiers: config.storage.tiers,
        fill_bytes_per_min: std::sync::atomic::AtomicI64::new(0),
        last_size: std::sync::atomic::AtomicU64::new(0),
        fifo_evicted_samples: std::sync::atomic::AtomicU64::new(0),
        retention_pruned_samples: std::sync::atomic::AtomicU64::new(0),
        tiered_source_rows: std::sync::atomic::AtomicU64::new(0),
        tier_band_rows: Default::default(),
    });
    let tiers = config.storage.tiers;
    let vitals_maint = storage_vitals.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(60));
        loop {
            interval.tick().await;

            // The whole tick is blocking DB work -- FIFO deletes and
            // vacuum can hold the writer for seconds on a full table --
            // so it runs on the blocking pool, never on a runtime worker.
            let db = db_maint.clone();
            let vitals = vitals_maint.clone();
            let tick = tokio::task::spawn_blocking(move || {
                // Net fill rate: delta of pre-eviction file size across
                // ticks (the interval is 60s, so a delta IS per-minute).
                // Signed on purpose: a capped database hovering at its
                // limit reports ~0, which is the demo's success signal.
                let size_now = db.db_size_bytes().unwrap_or(0);
                let prev = vitals
                    .last_size
                    .swap(size_now, std::sync::atomic::Ordering::Relaxed);
                if prev > 0 {
                    vitals.fill_bytes_per_min.store(
                        size_now as i64 - prev as i64,
                        std::sync::atomic::Ordering::Relaxed,
                    );
                }
                // Size-based FIFO: if DB exceeds max size, delete enough to free space
                if let Ok(stats) = db.global_stats() {
                    if stats.db_size_bytes > max_db_bytes && stats.total_samples > 0 {
                        // Calculate bytes to free, estimate samples to delete
                        let bytes_over = stats.db_size_bytes - max_db_bytes;
                        let avg_bytes_per_sample = stats.db_size_bytes / stats.total_samples.max(1);
                        // Delete 120% of estimated needed to account for index/overhead
                        let to_delete =
                            ((bytes_over / avg_bytes_per_sample.max(1)) * 6 / 5).max(100);

                        // Fair strategy waterlines the largest holders so
                        // a chatty target cannot evict a quiet target's
                        // only history; global deletes oldest regardless
                        // of owner (config escape hatch).
                        let deleted: usize = match fifo_strategy {
                            FifoStrategy::Fair => match db.target_sample_counts() {
                                Ok(per_target) => {
                                    let allocs = crate::storage::telemetry_db::allocate_evictions(
                                        &per_target,
                                        to_delete,
                                    );
                                    let mut total = 0usize;
                                    for (target, n) in &allocs {
                                        match db.delete_oldest_for_target(target, *n as usize) {
                                            Ok(d) => {
                                                total += d;
                                                tracing::info!(
                                                    "FIFO(fair) evicted {} oldest samples from {}",
                                                    d,
                                                    target
                                                );
                                            }
                                            Err(e) => tracing::warn!(
                                                "FIFO(fair) eviction failed for {}: {}",
                                                target,
                                                e
                                            ),
                                        }
                                    }
                                    total
                                }
                                Err(e) => {
                                    tracing::warn!(
                                        "per-target counts unavailable ({}), falling back to global FIFO",
                                        e
                                    );
                                    db.delete_oldest(to_delete as usize).unwrap_or(0)
                                }
                            },
                            FifoStrategy::Global => db.delete_oldest(to_delete as usize).unwrap_or(0),
                        };

                        if deleted > 0 {
                            vitals
                                .fifo_evicted_samples
                                .fetch_add(deleted as u64, std::sync::atomic::Ordering::Relaxed);
                            tracing::info!(
                                "DB size {:.0}MB > {:.0}MB limit, FIFO deleted {} oldest samples (~{:.0}MB)",
                                stats.db_size_bytes as f64 / 1_048_576.0,
                                max_db_bytes as f64 / 1_048_576.0,
                                deleted,
                                (deleted as u64 * avg_bytes_per_sample) as f64 / 1_048_576.0
                            );
                            // Reclaim freed pages immediately
                            let _ = db.incremental_vacuum();
                        }
                    }
                }

                // Retention ladder: convert aged rows to envelope
                // buckets, one bounded slice per tier per tick. The
                // FIFO above stays the size backstop and naturally
                // evicts the oldest (coarsest) rows first.
                if tiers.enabled {
                    let now_ms = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis() as u64;
                    const SLICE_MS: u64 = 600_000;
                    let full_cutoff =
                        now_ms.saturating_sub(tiers.full_resolution_minutes as u64 * 60_000);
                    let mid_cutoff =
                        now_ms.saturating_sub(tiers.mid_horizon_hours as u64 * 3_600_000);
                    for (tier, cutoff, bucket_ms) in [
                        (
                            crate::storage::telemetry_db::MID_TIER,
                            full_cutoff,
                            tiers.mid_bucket_seconds as u64 * 1_000,
                        ),
                        (
                            crate::storage::telemetry_db::COARSE_TIER,
                            mid_cutoff,
                            tiers.coarse_bucket_seconds as u64 * 1_000,
                        ),
                    ] {
                        match db.tier_pass(tier, cutoff, bucket_ms, SLICE_MS) {
                            Ok(pass) if pass.source_rows > 0 => {
                                vitals.tiered_source_rows.fetch_add(
                                    pass.source_rows,
                                    std::sync::atomic::Ordering::Relaxed,
                                );
                                tracing::info!(
                                    "tier {}: {} rows -> {} envelope buckets",
                                    tier,
                                    pass.source_rows,
                                    pass.bucket_rows
                                );
                            }
                            Ok(_) => {}
                            Err(e) => tracing::warn!("tier {} pass failed: {}", tier, e),
                        }
                    }
                    // Age-band populations for the storage panel
                    // (index-only range counts).
                    let bands = [
                        db.count_range(full_cutoff, i64::MAX as u64).unwrap_or(0),
                        db.count_range(mid_cutoff, full_cutoff).unwrap_or(0),
                        db.count_range(0, mid_cutoff).unwrap_or(0),
                    ];
                    for (slot, count) in vitals.tier_band_rows.iter().zip(bands) {
                        slot.store(count, std::sync::atomic::Ordering::Relaxed);
                    }
                }

                // Time-based retention as a safety net
                match prune_telemetry(&db, retention_hours) {
                    Ok(n) if n > 0 => {
                        vitals
                            .retention_pruned_samples
                            .fetch_add(n as u64, std::sync::atomic::Ordering::Relaxed);
                        tracing::info!("Pruned {} samples beyond retention", n)
                    }
                    _ => {}
                }

                // Audit retention (0 = keep forever)
                if audit_retention_days > 0 {
                    let now_ms = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis() as u64;
                    let cutoff = now_ms.saturating_sub(audit_retention_days as u64 * 86_400_000);
                    match db.prune_audit(cutoff) {
                        Ok(n) if n > 0 => {
                            tracing::info!("Pruned {} audit rows beyond retention", n)
                        }
                        _ => {}
                    }
                }
            })
            .await;
            if let Err(e) = tick {
                tracing::warn!("maintenance tick panicked: {}", e);
            }
        }
    });

    // Register each target's curated layouts with the database, the
    // same helper runtime Add Target uses.
    for (id, target) in &targets {
        crate::core::registration::register_layouts(
            &db,
            id,
            &target.config.name,
            target.config.telemetry_path().as_deref(),
        );
    }

    // Browser sessions live in the database so a restart keeps them;
    // the store loads the live ones and drops those that ended while
    // the server was down.
    let sessions = match SessionStore::open(
        db.clone(),
        SessionPolicy::from_config(&config.auth),
        now_ms(),
    ) {
        Ok(store) => Arc::new(store),
        Err(e) => {
            tracing::error!("Failed to load browser sessions: {}", e);
            std::process::exit(1);
        }
    };
    // The sweep ends sessions at their deadlines and closes their
    // telemetry sockets, whether or not a request arrives.
    if config.auth.enabled {
        let sweeper = sessions.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_millis(
                crate::core::session::SWEEP_EVERY_MS,
            ));
            loop {
                interval.tick().await;
                let store = sweeper.clone();
                match tokio::task::spawn_blocking(move || store.sweep(now_ms())).await {
                    Ok(ended) => {
                        for (user, reason) in ended {
                            tracing::info!("browser session of {}: {}", user, reason.describe());
                        }
                    }
                    Err(e) => tracing::warn!("session sweep panicked: {}", e),
                }
            }
        });
    }

    let state: AppState = Arc::new(RwLock::new(SharedState {
        config: config.clone(),
        targets,
        db,
        struct_dicts: global_dicts,
        rate_limiter: Arc::new(RateLimiter::default()),
        storage_vitals,
        sessions,
        stopping: false,
    }));

    // Honor `auto_connect = true` on each target. We dispatch the
    // connect calls in the background so a slow or unreachable target
    // doesn't block server startup.
    {
        let state_for_autoconnect = state.clone();
        let auto_ids: Vec<String> = config
            .targets
            .iter()
            .enumerate()
            .filter_map(|(i, t)| {
                if t.auto_connect {
                    Some(format!("target-{}", i))
                } else {
                    None
                }
            })
            .collect();
        if !auto_ids.is_empty() {
            tokio::spawn(async move {
                for id in auto_ids {
                    // Same snapshot-then-connect path as the HTTP handler:
                    // a slow target must not hold the state write guard
                    // (5 s TCP timeout each) while the API serves requests.
                    match do_connect_target(&state_for_autoconnect, &id).await {
                        Ok(ConnectAnswer::BroughtUp(status)) => {
                            tracing::info!("auto_connect: {} {}", id, status)
                        }
                        Ok(ConnectAnswer::Already(_)) => {}
                        Ok(ConnectAnswer::Refused) => {
                            tracing::warn!("auto_connect: {} refused: shutting down", id);
                        }
                        Ok(ConnectAnswer::Failed(e)) | Err((_, e)) => {
                            tracing::warn!("auto_connect: {} failed: {}", id, e);
                        }
                    }
                }
            });
        }
    }

    let app = build_router(
        state.clone(),
        &config.server.cors_allowed_origins,
        config.server.upload_max_mb,
    );

    tracing::info!("Zenith v{} starting on {}", env!("CARGO_PKG_VERSION"), addr);
    tracing::info!("Telemetry database: {}", db_path.display());
    tracing::info!(
        "Configured targets: {}",
        config
            .targets
            .iter()
            .map(|t| format!("{}({}:{})", t.name, t.host, t.port))
            .collect::<Vec<_>>()
            .join(", ")
    );

    let listener = match tokio::net::TcpListener::bind(addr).await {
        Ok(l) => l,
        Err(e) => {
            tracing::error!("Failed to bind {}: {}", addr, e);
            std::process::exit(1);
        }
    };

    // Graceful shutdown: wait for SIGINT/SIGTERM, then clean up.
    // `into_make_service_with_connect_info` is required so the
    // rate-limit middleware can extract the client IP via ConnectInfo.
    let shutdown_state = state.clone();
    let server = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        let ctrl_c = tokio::signal::ctrl_c();
        #[cfg(unix)]
        let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("failed to install SIGTERM handler");
        #[cfg(unix)]
        let terminate = sigterm.recv();
        #[cfg(not(unix))]
        let terminate = std::future::pending::<Option<()>>();

        tokio::select! {
            _ = ctrl_c => tracing::info!("Received SIGINT, shutting down"),
            _ = terminate => tracing::info!("Received SIGTERM, shutting down"),
        }
        shut_down_targets(&shutdown_state, SAMPLE_WRITER_FLUSH_LIMIT).await;
    });

    if let Err(e) = server.await {
        tracing::error!("Server error: {}", e);
        std::process::exit(1);
    }

    tracing::info!("Zenith shutdown complete");
}

/* ----------------------------- Tests ----------------------------- */

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::*;

    use std::future::Future;
    use std::pin::pin;
    use std::task::{Context, Poll, Waker};
    use std::time::Duration;

    use axum::body::Body;
    use axum::http::header;

    use crate::core::transport::StateWord;

    /* ---- Retention ---- */

    /// @test retention_hours = 0 keeps telemetry forever, as
    /// audit_retention_days = 0 keeps the audit log: the retention step
    /// deletes no sample and no latest value, however old. A nonzero
    /// retention deletes what is older than its window, latest values
    /// with it, and keeps the rest.
    #[test]
    fn zero_retention_hours_keeps_telemetry_forever() {
        const HOUR: u64 = 3_600_000;
        let (_dir, db) = temp_db();
        let now = now_ms();
        db.insert_batch(&[
            sample("Old.x", now - 30 * HOUR, 1.0),
            sample("New.y", now - 25 * HOUR, 2.0),
            sample("New.y", now - 5_000, 3.0),
        ])
        .unwrap();
        let latest = |db: &TelemetryDb| {
            let mut channels: Vec<String> = db
                .query_latest("target-0")
                .unwrap()
                .into_iter()
                .map(|s| s.channel.to_string())
                .collect();
            channels.sort();
            channels
        };

        assert_eq!(
            prune_telemetry(&db, 0).unwrap(),
            0,
            "retention_hours = 0 deleted telemetry"
        );
        assert_eq!(db.count().unwrap(), 3);
        assert_eq!(latest(&db), ["New.y", "Old.x"]);

        assert_eq!(prune_telemetry(&db, 24).unwrap(), 2);
        assert_eq!(db.count().unwrap(), 1);
        assert_eq!(latest(&db), ["New.y"]);
    }

    /* ---- Path uids ---- */

    /// @test A uid in a route path is hex digits, with or without the 0x
    /// prefix, as the console writes it there (a manifest fullUid
    /// without its prefix): each form reaches the link, and a uid that
    /// is not hex is refused before it.
    #[tokio::test]
    async fn path_uids_read_as_hex() {
        let server = Server::new(APEX_TARGET);
        for uid in ["00D000", "0x00D000", "d000"] {
            let (status, body) = server
                .get(&format!("/api/targets/target-0/inspect/{uid}?category=1"))
                .await;
            assert_eq!(status, StatusCode::BAD_GATEWAY, "{uid}: {body}");
        }
        let (status, body) = server
            .get("/api/targets/target-0/inspect/0xZZ?category=1")
            .await;
        assert_eq!(
            (status, body.as_str()),
            (StatusCode::BAD_REQUEST, "Invalid fullUid: 0xZZ")
        );
    }

    /* ---- Request bodies ---- */

    /// @test The preferences route rejects nested raw-value markers
    /// that could bypass the JSON depth limit, leaving the key absent.
    #[tokio::test]
    async fn a_body_built_to_overflow_the_json_reader_is_refused() {
        const KEY: &str = "/api/prefs/global/layout/main";
        let server = Server::new(APEX_TARGET);
        let mut nested = "1".to_string();
        for _ in 0..150 {
            let text = format!("{}{nested}{}", "[".repeat(120), "]".repeat(120))
                .replace('\\', "\\u005c")
                .replace('"', "\\u0022");
            nested = format!(r#"{{"$serde_json::private::RawValue":"{text}"}}"#);
        }
        let (status, body) = server
            .call(
                axum::http::Request::put(KEY)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(nested))
                    .unwrap(),
            )
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert!(body.contains("unsupported nesting"), "{body}");
        let (status, _) = server.get(KEY).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    /* ---- Connect admission and shutdown ---- */

    /// A context whose waker does nothing: the admission tests poll a
    /// connect by hand, so each step it takes is one the test chose.
    fn cx() -> Context<'static> {
        Context::from_waker(Waker::noop())
    }

    /// A server with one apex target dialing `peer`, a loopback listener
    /// nobody accepts on, and one poll row, so a connect that brings the
    /// link up also starts a poll.
    fn dialing_server() -> (std::net::TcpListener, Server) {
        let peer = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        peer.set_nonblocking(true).unwrap();
        let port = peer.local_addr().unwrap().port();
        let server = Server::new(&format!(
            r#"
            [[targets]]
            name = "apex"
            host = "127.0.0.1"
            port = {port}
            [[targets.poll]]
            uid = "0x00D000"
            category = 4
            rate_hz = 1.0
            "#
        ));
        (peer, server)
    }

    /// Whether the target dialed `peer`: a connection its link opened is
    /// queued for accept within moments of the connect returning.
    async fn dialed(peer: &std::net::TcpListener) -> bool {
        for _ in 0..50 {
            match peer.accept() {
                Ok(_) => return true,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    tokio::time::sleep(Duration::from_millis(1)).await
                }
                Err(e) => panic!("accept: {e}"),
            }
        }
        false
    }

    /// @test Once shutdown has begun no connect is admitted: the entry
    /// check refuses at once, without waiting for the link (held here,
    /// as an upload holds it), and the target is never dialed.
    #[tokio::test]
    async fn a_connect_asked_for_once_shutdown_began_is_refused_at_entry() {
        let (peer, server) = dialing_server();
        server.state.write().await.stopping = true;
        let link = server.link("target-0").await;
        let held = link.lock().await;

        let answer = pin!(do_connect_target(&server.state, "target-0")).poll(&mut cx());
        assert!(
            matches!(answer, Poll::Ready(Ok(ConnectAnswer::Refused))),
            "{answer:?}"
        );
        drop(held);
        assert!(!dialed(&peer).await, "a refused connect dialed the target");
    }

    /// @test A connect that waited for the link behind another caller
    /// looks again once it holds it: shutdown began while it waited, so
    /// it is refused and never dials, although it passed the entry check.
    #[tokio::test]
    async fn a_connect_that_waited_for_the_link_is_refused_once_shutdown_began() {
        let (peer, server) = dialing_server();
        let link = server.link("target-0").await;
        let held = link.lock().await;

        let mut connect = pin!(do_connect_target(&server.state, "target-0"));
        assert!(
            connect.as_mut().poll(&mut cx()).is_pending(),
            "the connect did not wait for the link"
        );
        server.state.write().await.stopping = true;
        drop(held);

        assert_eq!(connect.await, Ok(ConnectAnswer::Refused));
        assert!(
            !dialed(&peer).await,
            "the connect dialed once shutdown began"
        );
        assert_eq!(link.lock().await.state_word(), None);
    }

    /// @test A connect that completes after shutdown began is torn down
    /// and refused: it passed both checks before shutdown began and
    /// dialed, shutdown began before it finished, and it finds that under
    /// the write guard, so it takes the link it brought up down again
    /// and registers no router and no poll.
    #[tokio::test]
    async fn a_connect_completing_after_shutdown_began_is_torn_down_and_refused() {
        let (peer, server) = dialing_server();
        let state = &server.state;
        let link = server.link("target-0").await;

        // Park the connect at its second check: the link is held while
        // it passes the entry check, the state's write guard while it
        // takes the link.
        let held = link.lock().await;
        let mut connect = pin!(do_connect_target(state, "target-0"));
        assert!(connect.as_mut().poll(&mut cx()).is_pending());
        let guard = state.write().await;
        drop(held);
        assert!(connect.as_mut().poll(&mut cx()).is_pending());

        // Release the second check with a writer queued behind it, the
        // shutdown snapshot's stand-in: the connect reads shutdown not
        // begun and dials, and the writer gets the guard before the
        // connect's completion asks for it.
        drop(guard);
        let mut shutdown = pin!(state.write());
        assert!(shutdown.as_mut().poll(&mut cx()).is_pending());
        assert!(connect.as_mut().poll(&mut cx()).is_pending());
        let Poll::Ready(mut st) = shutdown.as_mut().poll(&mut cx()) else {
            panic!("the shutdown stand-in never got the guard");
        };
        st.stopping = true;
        drop(st);

        assert_eq!(connect.await, Ok(ConnectAnswer::Refused));
        assert!(dialed(&peer).await, "the connect never dialed");
        assert_eq!(
            link.lock().await.state_word(),
            None,
            "the link it brought up is still up"
        );
        let st = state.read().await;
        let target = &st.targets["target-0"];
        assert!(target._router_handle.is_none(), "a router was registered");
        assert!(target._poll_handles.is_empty(), "a poll was registered");
    }

    /// A task standing in for a router or a poll, and a receiver that
    /// resolves once the task is cancelled and dropped.
    fn stand_in() -> (
        tokio::task::JoinHandle<()>,
        tokio::sync::oneshot::Receiver<()>,
    ) {
        let (alive, gone) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            let _alive = alive;
            std::future::pending::<()>().await
        });
        (task, gone)
    }

    /// @test The shutdown snapshot closes connect admission and stops
    /// every target's router and polls under the write guard, then takes
    /// each link that is up from our side down, waiting for a link an
    /// upload holds without holding the guard, so requests are served
    /// meanwhile. A listening link ends; a link never brought up stays
    /// down; a connect asked for afterwards is refused.
    #[tokio::test]
    async fn shutdown_closes_admission_and_takes_every_link_down() {
        let server = Server::new(
            r#"
            [[targets]]
            name = "listener"
            host = "127.0.0.1"
            port = 9
            protocol = "ccsds-spp"
            carrier = "udp"
            listen_port = 0
            [[targets]]
            name = "apex"
            host = "127.0.0.1"
            port = 9
            "#,
        );
        let state = &server.state;
        let listener = server.link("target-0").await;
        listener.lock().await.connect("127.0.0.1", 9).await.unwrap();
        assert_eq!(
            listener.lock().await.state_word(),
            Some(StateWord::Listening)
        );
        let (router, router_gone) = stand_in();
        let (poll, poll_gone) = stand_in();
        {
            let mut st = state.write().await;
            let target = st.targets.get_mut("target-0").unwrap();
            target._router_handle = Some(router);
            target._poll_handles.push(poll);
        }

        let apex = server.link("target-1").await;
        let held = apex.lock().await;
        let mut shutdown = pin!(shut_down_targets(state, SAMPLE_WRITER_FLUSH_LIMIT));
        assert!(shutdown.as_mut().poll(&mut cx()).is_pending());
        {
            let st = state
                .try_read()
                .expect("the shutdown holds the state's guard while it waits for a link");
            assert!(st.stopping);
            assert!(st
                .targets
                .values()
                .all(|t| t._router_handle.is_none() && t._poll_handles.is_empty()));
        }
        drop(held);
        shutdown.await;

        for (task, gone) in [("router", router_gone), ("poll", poll_gone)] {
            let dropped = tokio::time::timeout(Duration::from_secs(1), gone).await;
            assert!(matches!(dropped, Ok(Err(_))), "the {task} was not stopped");
        }
        assert_eq!(listener.lock().await.state_word(), None);
        assert_eq!(apex.lock().await.state_word(), None);
        assert_eq!(
            do_connect_target(state, "target-1").await,
            Ok(ConnectAnswer::Refused)
        );
    }

    /* ---- Passwords and sample writers ---- */

    /// @test `--hash-password` hashes the password as typed, only the
    /// line ending removed, since sign-in compares the password exactly
    /// as it is sent: edge spaces stay, a CRLF or no line ending at all
    /// reads the same, and an empty or blank line holds no password.
    #[test]
    fn a_hashed_password_keeps_its_edge_spaces() {
        assert_eq!(
            password_from_line("  pass phrase \n"),
            Some("  pass phrase ")
        );
        assert_eq!(password_from_line("secret\r\n"), Some("secret"));
        assert_eq!(password_from_line("secret"), Some("secret"));
        assert_eq!(password_from_line("\n"), None);
        assert_eq!(password_from_line(" \t \n"), None);
    }

    /// @test Shutdown waits for each target's sample writer to write what
    /// it holds: the samples broadcast before the stop signal are in the
    /// database when shutdown returns, though another connection held
    /// the database's write lock when it began.
    #[tokio::test]
    async fn shutdown_waits_for_the_sample_writers() {
        let server = Server::new(APEX_TARGET);
        let blocker = rusqlite::Connection::open(server.dir.path().join("zenith.db")).unwrap();
        blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
        {
            let mut st = server.state.write().await;
            let target = st.targets.get_mut("target-0").unwrap();
            target.sample_writer = Some(spawn_sample_writer(
                "target-0".to_string(),
                server.db.clone(),
                target.sample_tx.subscribe(),
                target.metrics.clone(),
            ));
            for i in 0..10u64 {
                target
                    .sample_tx
                    .send(sample("A.x", 1_000 + i, i as f64))
                    .unwrap();
            }
        }
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            blocker.execute_batch("ROLLBACK").unwrap();
        });

        shut_down_targets(&server.state, SAMPLE_WRITER_FLUSH_LIMIT).await;
        assert_eq!(
            server.db.count().unwrap(),
            10,
            "shutdown returned before the writer wrote its samples"
        );
        release.join().unwrap();
    }

    /// @test The writers' budget bounds the process, not only the
    /// shutdown call: with a stand-in writer that blocks 25 times its
    /// budget, shutdown waits out the budget and returns, and the
    /// runtime it ran on, dropped as main's is on return, ends at once
    /// instead of waiting for the writer.
    #[test]
    fn a_writer_past_its_budget_does_not_hold_the_runtime() {
        const BUDGET: Duration = Duration::from_millis(200);
        const WRITER_BLOCKS: Duration = Duration::from_secs(5);
        let (release, held) = std::sync::mpsc::channel::<()>();
        let started = std::time::Instant::now();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let returned = runtime.block_on(async move {
            let server = Server::new(APEX_TARGET);
            let writer = std::thread::spawn(move || {
                let _ = held.recv_timeout(WRITER_BLOCKS);
            });
            let mut st = server.state.write().await;
            st.targets.get_mut("target-0").unwrap().sample_writer = Some(writer);
            drop(st);
            shut_down_targets(&server.state, BUDGET).await;
            started.elapsed()
        });
        drop(runtime);
        let ended = started.elapsed();
        let _ = release.send(());

        assert!(
            returned >= BUDGET && returned < WRITER_BLOCKS / 2,
            "shutdown returned after {returned:?}, its writers' budget {BUDGET:?}"
        );
        assert!(
            ended < WRITER_BLOCKS / 2,
            "the runtime ended after {ended:?}, held by a writer past its {BUDGET:?} budget"
        );
    }
}
