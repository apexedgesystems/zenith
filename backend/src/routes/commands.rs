//! Commands to the vehicle: no-op, health, inspect, a catalog command, file
//! upload, executive restart and library swap, and the catalog itself.

use std::net::SocketAddr;

use axum::extract::{ConnectInfo, Path, State};
use axum::http::StatusCode;
use axum::response::Json;
use serde::{Deserialize, Serialize};

use crate::core::config_manager::parse_num_u32;
use crate::core::transport::unsupported_op;
use crate::{path_uid, record_audit, target_client, Actor, AppState};

#[derive(Serialize)]
pub(crate) struct CommandResponse {
    status: u8,
    status_name: String,
    /// True when the command ran deferred: a QUEUED interim preceded
    /// this terminal COMPLETION frame.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    queued: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    extra_hex: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    extra_length: Option<usize>,
}

#[derive(Deserialize)]
pub(crate) struct InspectQuery {
    category: u8,
    #[serde(default)]
    offset: u16,
    #[serde(default)]
    length: u16,
}

#[derive(Deserialize)]
pub(crate) struct SendCommandRequest {
    /// Component fullUid: "0x" hex ("0x00D000") or decimal ("53248")
    full_uid: String,
    /// Opcode: "0x" hex ("0x0100") or decimal ("256")
    opcode: String,
    /// Payload as hex string (optional, e.g., "0102030405")
    #[serde(default)]
    payload_hex: String,
}

pub(crate) fn to_cmd_response(resp: crate::protocol::aproto::AckResponse) -> CommandResponse {
    CommandResponse {
        status: resp.status,
        status_name: resp.status_name,
        queued: resp.queued,
        extra_hex: if resp.extra.is_empty() {
            None
        } else {
            Some(hex::encode(&resp.extra))
        },
        extra_length: if resp.extra.is_empty() {
            None
        } else {
            Some(resp.extra.len())
        },
    }
}

pub(crate) async fn target_noop(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<CommandResponse>, (StatusCode, String)> {
    let (client, _) = target_client(&state, &id).await?;
    let mut link = client.lock().await;
    let proto = link.protocol();
    let Some(cli) = link.aproto() else {
        return Err((StatusCode::NOT_IMPLEMENTED, unsupported_op("noop", proto)));
    };
    let resp = cli
        .noop()
        .await
        .map_err(|e| (StatusCode::BAD_GATEWAY, format!("{}", e)))?;
    Ok(Json(to_cmd_response(resp)))
}

pub(crate) async fn target_health(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<CommandResponse>, (StatusCode, String)> {
    let (client, _) = target_client(&state, &id).await?;
    let mut link = client.lock().await;
    let proto = link.protocol();
    let Some(cli) = link.aproto() else {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            unsupported_op("health command", proto),
        ));
    };
    let resp = cli
        .get_health()
        .await
        .map_err(|e| (StatusCode::BAD_GATEWAY, format!("{}", e)))?;
    Ok(Json(to_cmd_response(resp)))
}

pub(crate) async fn target_inspect(
    State(state): State<AppState>,
    Path((id, uid_str)): Path<(String, String)>,
    axum::extract::Query(query): axum::extract::Query<InspectQuery>,
) -> Result<Json<CommandResponse>, (StatusCode, String)> {
    let full_uid = path_uid(&uid_str)?;

    let (client, _) = target_client(&state, &id).await?;
    let mut link = client.lock().await;
    let proto = link.protocol();
    let Some(cli) = link.aproto() else {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            unsupported_op("inspect", proto),
        ));
    };
    let resp = cli
        .inspect(full_uid, query.category, query.offset, query.length)
        .await
        .map_err(|e| (StatusCode::BAD_GATEWAY, format!("{}", e)))?;
    Ok(Json(to_cmd_response(resp)))
}

/// Upload a file to the target filesystem via APROTO file transfer.
pub(crate) async fn upload_file(
    State(state): State<AppState>,
    axum::Extension(actor): axum::Extension<Actor>,
    Path(id): Path<String>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Json(body): Json<FileUploadRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let (client, db_for_audit) = target_client(&state, &id).await?;
    let max_bytes = {
        let st = state.read().await;
        st.config.server.upload_max_mb as usize * 1024 * 1024
    };

    // Path policy: relative, no parent traversal -- this string lands
    // on the target's filesystem verbatim.
    if body.remote_path.starts_with('/')
        || body.remote_path.split('/').any(|seg| seg == "..")
        || body.remote_path.is_empty()
    {
        return Err((
            StatusCode::BAD_REQUEST,
            "remote_path must be relative with no parent traversal".to_string(),
        ));
    }

    // Cap BEFORE decoding: base64 length bounds the decoded size, so an
    // oversized body is rejected without materializing it.
    if body.content_base64.len() / 4 * 3 > max_bytes {
        return Err((
            StatusCode::PAYLOAD_TOO_LARGE,
            format!("upload exceeds {} MB cap", max_bytes / 1024 / 1024),
        ));
    }

    // Decode base64 file content
    use base64::Engine;
    let data = base64::engine::general_purpose::STANDARD
        .decode(&body.content_base64)
        .map_err(|e| (StatusCode::BAD_REQUEST, format!("Invalid base64: {}", e)))?;

    // RTS destinations get the author-time sequence check.
    if in_rts_directory(&body.remote_path) {
        let dicts = {
            state
                .read()
                .await
                .targets
                .get(&id)
                .map(|t| t.struct_dicts.clone())
        };
        if let Some(dicts) = dicts {
            if let Err(reason) = crate::core::sequence::validate_rts_upload(&dicts, &data) {
                return Err((StatusCode::UNPROCESSABLE_ENTITY, reason));
            }
        }
    }

    let detail = format!("path={} bytes={}", body.remote_path, data.len());
    let ip_str = addr.ip().to_string();

    let mut link = client.lock().await;
    let proto = link.protocol();
    let Some(cli) = link.aproto() else {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            unsupported_op("file upload", proto),
        ));
    };
    let result = cli.upload_file(&body.remote_path, &data).await;
    drop(link);

    match result {
        Ok(resp) => {
            let status = if resp.status == 0 {
                "ok".to_string()
            } else {
                format!("nak: {}", resp.status_name)
            };
            record_audit(
                &db_for_audit,
                &actor.0,
                "upload_file",
                Some(&id),
                Some(&detail),
                &status,
                Some(&ip_str),
            );
            Ok(Json(serde_json::json!({
                "status": resp.status,
                "status_name": resp.status_name,
                "remote_path": body.remote_path,
                "uploaded_bytes": data.len(),
            })))
        }
        Err(e) => {
            let err_msg = format!("Upload failed: {}", e);
            record_audit(
                &db_for_audit,
                &actor.0,
                "upload_file",
                Some(&id),
                Some(&detail),
                &format!("err: {}", err_msg),
                Some(&ip_str),
            );
            Err((StatusCode::BAD_GATEWAY, err_msg))
        }
    }
}

/// Whether an upload's remote path puts the file in a directory named
/// `rts`, where the vehicle loads sequence plans from (the console's
/// destination is bank_a/rts/). A directory whose name merely ends in
/// "rts" (parts/, shirts/) is not one, nor is a file named rts.
pub(crate) fn in_rts_directory(remote_path: &str) -> bool {
    let mut parts = remote_path.split('/');
    parts.next_back();
    parts.any(|dir| dir == "rts")
}

#[derive(Deserialize)]
pub(crate) struct FileUploadRequest {
    remote_path: String,
    content_base64: String,
}

#[derive(Deserialize)]
pub(crate) struct SwapLibraryRequest {
    component_name: String,
    #[serde(default)]
    instance_index: u32,
    #[serde(default = "default_inactive_bank")]
    inactive_bank: String,
    content_base64: String,
}

pub(crate) fn default_inactive_bank() -> String {
    "bank_b".to_string()
}

/// Restart the executive on a target via RELOAD_EXECUTIVE (0x0127).
///
/// Apex defers the execv() until the ACK is on the wire, so a healthy
/// restart returns a normal SUCCESS response here; the client helper
/// then disconnects because the process image is about to be replaced
/// and the socket will drop. An error from this path is therefore a
/// real failure (the ACK never arrived), not the expected close --
/// callers reconnect after a few seconds.
pub(crate) async fn restart_target(
    State(state): State<AppState>,
    axum::Extension(actor): axum::Extension<Actor>,
    Path(id): Path<String>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let (client, db_for_audit) = target_client(&state, &id).await?;
    let ip_str = addr.ip().to_string();

    let mut link = client.lock().await;
    let proto = link.protocol();
    let Some(cli) = link.aproto() else {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            unsupported_op("executive restart", proto),
        ));
    };
    let result = cli.restart_executive().await;
    drop(link);

    match result {
        Ok(resp) => {
            record_audit(
                &db_for_audit,
                &actor.0,
                "restart_executive",
                Some(&id),
                Some("execve restart, connection closed as expected"),
                "ok",
                Some(&ip_str),
            );
            Ok(Json(serde_json::json!({
                "status": resp.status,
                "status_name": resp.status_name,
                "note": "executive is restarting; reconnect after ~3 seconds",
            })))
        }
        Err(e) => {
            let err_msg = format!("{}", e);
            record_audit(
                &db_for_audit,
                &actor.0,
                "restart_executive",
                Some(&id),
                None,
                &format!("err: {}", err_msg),
                Some(&ip_str),
            );
            Err((StatusCode::BAD_GATEWAY, err_msg))
        }
    }
}

/// Hot-swap a component's shared library: lock, upload .so, reload, auto-unlock.
pub(crate) async fn swap_library(
    State(state): State<AppState>,
    axum::Extension(actor): axum::Extension<Actor>,
    Path((id, uid_str)): Path<(String, String)>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Json(body): Json<SwapLibraryRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let (client, db_for_audit) = target_client(&state, &id).await?;

    let full_uid = path_uid(&uid_str)?;

    use base64::Engine;
    let data = base64::engine::general_purpose::STANDARD
        .decode(&body.content_base64)
        .map_err(|e| (StatusCode::BAD_REQUEST, format!("Invalid base64: {}", e)))?;

    if data.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "empty .so payload".to_string()));
    }
    let max_bytes = {
        let st = state.read().await;
        st.config.server.upload_max_mb as usize * 1024 * 1024
    };
    if data.len() > max_bytes {
        return Err((
            StatusCode::PAYLOAD_TOO_LARGE,
            format!("library exceeds {} MB cap", max_bytes / 1024 / 1024),
        ));
    }
    // These strings become a target filesystem path.
    if body.component_name.contains('/')
        || body.component_name.contains("..")
        || body.inactive_bank.contains('/')
        || body.inactive_bank.contains("..")
    {
        return Err((
            StatusCode::BAD_REQUEST,
            "component_name and inactive_bank must be plain names".to_string(),
        ));
    }

    let detail = format!(
        "uid=0x{:06X} comp={} idx={} bank={} bytes={}",
        full_uid,
        body.component_name,
        body.instance_index,
        body.inactive_bank,
        data.len()
    );
    let ip_str = addr.ip().to_string();

    let mut link = client.lock().await;
    let proto = link.protocol();
    let Some(cli) = link.aproto() else {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            unsupported_op("library swap", proto),
        ));
    };
    let result = cli
        .swap_library(
            full_uid,
            &body.component_name,
            body.instance_index,
            &body.inactive_bank,
            &data,
        )
        .await;
    drop(link);

    match result {
        Ok(resp) => {
            let status = if resp.status == 0 {
                "ok".to_string()
            } else {
                format!("nak: {}", resp.status_name)
            };
            record_audit(
                &db_for_audit,
                &actor.0,
                "swap_library",
                Some(&id),
                Some(&detail),
                &status,
                Some(&ip_str),
            );
            Ok(Json(serde_json::json!({
                "status": resp.status,
                "status_name": resp.status_name,
                "uploaded_bytes": data.len(),
            })))
        }
        Err(e) => {
            let err_msg = format!("{}", e);
            record_audit(
                &db_for_audit,
                &actor.0,
                "swap_library",
                Some(&id),
                Some(&detail),
                &format!("err: {}", err_msg),
                Some(&ip_str),
            );
            Err((StatusCode::BAD_GATEWAY, err_msg))
        }
    }
}

pub(crate) async fn get_commands_config(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let st = state.read().await;
    let target = st
        .targets
        .get(&id)
        .ok_or((StatusCode::NOT_FOUND, format!("Target '{}' not found", id)))?;

    match &target.commands_config {
        Some(cc) => Ok(Json(serde_json::json!({
            "quickCommands": cc.quick_commands,
            "components": cc.components,
        }))),
        None => Ok(Json(serde_json::json!({
            "quickCommands": [],
            "components": {},
        }))),
    }
}

pub(crate) async fn send_command(
    State(state): State<AppState>,
    axum::Extension(actor): axum::Extension<Actor>,
    Path(id): Path<String>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Json(body): Json<SendCommandRequest>,
) -> Result<Json<CommandResponse>, (StatusCode, String)> {
    let (client, db_for_audit) = target_client(&state, &id).await?;

    // "0x" hex or decimal, the convention of every number in target
    // configuration: the console sends 0x strings, and an all-digit
    // string is decimal.
    let full_uid = parse_num_u32(&body.full_uid).ok_or_else(|| {
        (
            StatusCode::BAD_REQUEST,
            format!("Invalid fullUid: {}", body.full_uid),
        )
    })?;
    let opcode = parse_num_u32(&body.opcode)
        .and_then(|v| u16::try_from(v).ok())
        .ok_or_else(|| {
            (
                StatusCode::BAD_REQUEST,
                format!("Invalid opcode: {}", body.opcode),
            )
        })?;

    // Parse payload hex
    let payload = if body.payload_hex.is_empty() {
        Vec::new()
    } else {
        hex::decode(&body.payload_hex)
            .map_err(|_| (StatusCode::BAD_REQUEST, "Invalid payload_hex".to_string()))?
    };

    let detail = format!(
        "uid=0x{:06X} opcode=0x{:04X} payload_len={}",
        full_uid,
        opcode,
        payload.len()
    );
    let ip_str = addr.ip().to_string();

    let mut link = client.lock().await;
    let proto = link.protocol();
    let Some(cli) = link.aproto() else {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            unsupported_op("raw command", proto),
        ));
    };
    let result = cli.send_command(full_uid, opcode, &payload).await;
    drop(link);

    match result {
        Ok(resp) => {
            let status = if resp.status == 0 {
                "ok".to_string()
            } else {
                format!("nak: {}", resp.status_name)
            };
            record_audit(
                &db_for_audit,
                &actor.0,
                "send_command",
                Some(&id),
                Some(&detail),
                &status,
                Some(&ip_str),
            );
            Ok(Json(to_cmd_response(resp)))
        }
        Err(e) => {
            let err_msg = format!("{}", e);
            record_audit(
                &db_for_audit,
                &actor.0,
                "send_command",
                Some(&id),
                Some(&detail),
                &format!("err: {}", err_msg),
                Some(&ip_str),
            );
            Err((StatusCode::BAD_GATEWAY, err_msg))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::*;

    use std::collections::HashMap;

    use axum::http::Method;
    use serde_json::json;

    use crate::core::config_manager::{ComponentDict, StructDictionary};
    use crate::protocol;

    /// @test The command route reads a number as hex only with a 0x
    /// prefix, and as decimal otherwise: the console's 0x body, its
    /// upper-case spelling and the same uid and opcode in decimal are
    /// one command at the link, each attempt audited as uid 0x00D000,
    /// opcode 0x0100. Bare hex digits, an opcode past 16 bits and an
    /// empty uid are refused before the link.
    #[tokio::test]
    async fn command_numbers_read_as_hex_with_0x_and_decimal_otherwise() {
        let server = Server::new(APEX_TARGET);
        let command = |uid: &str, opcode: &str| json!({ "full_uid": uid, "opcode": opcode });
        let uri = "/api/targets/target-0/command";

        for (uid, opcode) in [
            ("0x00D000", "0x0100"),
            ("0X00d000", "0X100"),
            ("53248", "256"),
        ] {
            let (status, body) = server.post(uri, command(uid, opcode)).await;
            assert_eq!(status, StatusCode::BAD_GATEWAY, "{uid} {opcode}: {body}");
        }
        let details: Vec<String> = server
            .audit()
            .into_iter()
            .map(|e| e.detail.unwrap_or_default())
            .collect();
        assert_eq!(details, ["uid=0x00D000 opcode=0x0100 payload_len=0"; 3]);

        for (uid, opcode, refusal) in [
            ("D000", "0x0100", "Invalid fullUid: D000"),
            ("0x00D000", "65536", "Invalid opcode: 65536"),
            ("0x00D000", "0x10000", "Invalid opcode: 0x10000"),
            ("", "0x0100", "Invalid fullUid: "),
        ] {
            let (status, body) = server.post(uri, command(uid, opcode)).await;
            assert_eq!(
                (status, body.as_str()),
                (StatusCode::BAD_REQUEST, refusal),
                "{uid} {opcode}"
            );
        }
        assert_eq!(
            server.audit().len(),
            3,
            "a refused command reached the link"
        );
    }

    /// Dictionaries describing a sequence plan, the vehicle's shape in
    /// miniature: a 32-byte plan of an 8-byte header and two 12-byte
    /// steps, each with its delay and timeout in cycles.
    fn sequence_dicts() -> StructDictionary {
        let dict: ComponentDict = serde_json::from_value(json!({
            "component": "Action",
            "structs": {
                "StandaloneSequenceTprm": { "category": "PROTOCOL", "size": 32, "fields": [
                    { "name": "sequenceId", "type": "uint", "offset": 0, "size": 2 },
                    { "name": "stepCount", "type": "uint", "offset": 4, "size": 1 },
                    { "name": "type", "type": "uint", "offset": 6, "size": 1 },
                    { "name": "steps", "type": "array", "offset": 8, "size": 24 },
                ]},
                "StandaloneStepTprm": { "category": "STRUCT", "size": 12, "fields": [
                    { "name": "actionType", "type": "uint", "offset": 0, "size": 1 },
                    { "name": "delayCycles", "type": "uint", "offset": 4, "size": 4 },
                    { "name": "timeoutCycles", "type": "uint", "offset": 8, "size": 4 },
                ]},
            },
        }))
        .unwrap();
        StructDictionary {
            components: HashMap::from([("Action".to_string(), dict)]),
        }
    }

    /// @test An upload is checked as an RTS sequence only when it goes
    /// into a directory named rts: a plan the vehicle would refuse at
    /// load is refused (422) on its way to bank_a/rts/ or rts/, while
    /// the same bytes to parts/, to shirts/ or to a file named rts go on
    /// to the link.
    #[tokio::test]
    async fn only_uploads_into_an_rts_directory_are_checked_as_sequences() {
        use base64::Engine;
        let server = Server::with_dicts(APEX_TARGET, sequence_dicts());
        // One RTS step whose timeout expires within its own delay.
        let mut plan = vec![0u8; 32];
        plan[4] = 1;
        plan[12..16].copy_from_slice(&30u32.to_le_bytes());
        plan[16..20].copy_from_slice(&30u32.to_le_bytes());
        let plan = base64::engine::general_purpose::STANDARD.encode(&plan);
        let upload = |path: &str| json!({ "remote_path": path, "content_base64": plan });
        let uri = "/api/targets/target-0/upload";

        for path in ["bank_a/rts/seq1.bin", "rts/seq1.bin"] {
            let (status, body) = server.post(uri, upload(path)).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{path}: {body}");
            assert!(
                body.contains("TIMEOUT_SHORTER_THAN_DELAY"),
                "{path}: {body}"
            );
        }
        for path in ["parts/blob.bin", "bank_a/shirts/seq1.bin", "bank_a/rts"] {
            let (status, body) = server.post(uri, upload(path)).await;
            assert_eq!(
                (status, body.as_str()),
                (StatusCode::BAD_GATEWAY, "Upload failed: not connected"),
                "{path}"
            );
        }
    }

    /// @test The no-op and health routes send their command to the
    /// executive and answer with its acknowledgement; on a link that is
    /// down both answer 502, and for an unknown target 404.
    #[tokio::test]
    async fn noop_and_health_over_http_answer_with_the_vehicles_ack() {
        use protocol::aproto::{EXEC_GET_HEALTH, SYS_NOOP};
        let (vehicle, sent) = vehicle_answering(vec![(EXEC_GET_HEALTH, vec![0xAB, 0xCD])]).await;
        let server = server_for(vehicle);
        let noop = || request(Method::POST, "/api/targets/target-0/noop", &[], None);

        let (status, body) = server.call(noop()).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
        let (status, body) = server.get("/api/targets/target-0/health").await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
        let (status, body) = server.get("/api/targets/target-9/health").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

        let link = server.link("target-0").await;
        link.lock()
            .await
            .connect(&vehicle.ip().to_string(), vehicle.port())
            .await
            .unwrap();
        let (status, body) = server.call(noop()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            parsed(&body),
            json!({ "status": 0, "status_name": "SUCCESS" })
        );
        let (status, body) = server.get("/api/targets/target-0/health").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            parsed(&body),
            json!({ "status": 0, "status_name": "SUCCESS", "extra_hex": "abcd", "extra_length": 2 })
        );
        assert_eq!(
            *sent.lock().unwrap(),
            [(SYS_NOOP, vec![]), (EXEC_GET_HEALTH, vec![])]
        );
        link.lock().await.disconnect();
    }

    /// @test A restart over HTTP sends the executive its restart
    /// command, leaves the link down, as the executive closes it, and is
    /// audited; on a link already down it is a 502 audited as the error.
    #[tokio::test]
    async fn a_restart_over_http_takes_the_link_down_and_is_audited() {
        let (vehicle, sent) = vehicle_answering(vec![]).await;
        let server = server_for(vehicle);
        let restart = || request(Method::POST, "/api/targets/target-0/restart", &[], None);

        let (status, body) = server.call(restart()).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");

        let link = server.link("target-0").await;
        link.lock()
            .await
            .connect(&vehicle.ip().to_string(), vehicle.port())
            .await
            .unwrap();
        let (status, body) = server.call(restart()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let answer = parsed(&body);
        assert_eq!(
            (&answer["status"], &answer["status_name"]),
            (&json!(0), &json!("SUCCESS"))
        );
        assert_eq!(*sent.lock().unwrap(), [(0x0127, vec![])]);
        assert_eq!(link.lock().await.state_word(), None, "the link is still up");

        let rows = audited(&server);
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert_eq!(rows[0].0, "restart_executive");
        assert!(rows[0].2.starts_with("err: "), "{rows:?}");
        assert_eq!(
            rows[1],
            (
                "restart_executive".to_string(),
                Some("execve restart, connection closed as expected".to_string()),
                "ok".to_string()
            )
        );
    }

    /// @test A library swap over HTTP locks the component, uploads the
    /// library's bytes and reloads it, and is audited with what was
    /// swapped. A body that is not base64, an empty library and a name
    /// carrying a path are refused with 400 before the link is touched
    /// and are not audited; a link that is down is a 502 audited as the
    /// error.
    #[tokio::test]
    async fn a_library_swap_over_http_uploads_the_library_and_is_audited() {
        use base64::Engine;
        let (vehicle, sent) = vehicle_answering(vec![]).await;
        let server = server_for(vehicle);
        let library = b"\x7fELF not really".to_vec();
        let encoded = base64::engine::general_purpose::STANDARD.encode(&library);
        let uri = "/api/targets/target-0/components/00D000/library";
        let body = |name: &str, bank: &str, content: &str| {
            json!({
                "component_name": name,
                "instance_index": 2,
                "inactive_bank": bank,
                "content_base64": content
            })
        };

        let link = server.link("target-0").await;
        link.lock()
            .await
            .connect(&vehicle.ip().to_string(), vehicle.port())
            .await
            .unwrap();
        for (label, refused) in [
            ("not base64", body("Motor", "bank_b", "***")),
            ("an empty library", body("Motor", "bank_b", "")),
            ("a path in the name", body("../Motor", "bank_b", &encoded)),
            ("a path in the bank", body("Motor", "bank/b", &encoded)),
        ] {
            let (status, text) = server.post(uri, refused).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{label}: {text}");
        }
        assert!(sent.lock().unwrap().is_empty(), "a refused swap was sent");
        assert!(server.audit().is_empty(), "a refused swap was audited");

        let (status, text) = server.post(uri, body("Motor", "bank_b", &encoded)).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(
            parsed(&text),
            json!({ "status": 0, "status_name": "SUCCESS", "uploaded_bytes": library.len() })
        );
        let uid = 0x00D000u32.to_le_bytes().to_vec();
        {
            let commands = sent.lock().unwrap();
            assert_eq!(commands.first(), Some(&(0x0114, uid.clone())), "lock first");
            assert_eq!(commands.last(), Some(&(0x0126, uid)), "reload last");
            let uploaded: Vec<u8> = commands
                .iter()
                .filter(|(opcode, _)| *opcode == protocol::aproto::FILE_CHUNK)
                .flat_map(|(_, payload)| payload[2..].to_vec())
                .collect();
            assert_eq!(uploaded, library);
        }
        link.lock().await.disconnect();

        let (status, text) = server.post(uri, body("Motor", "bank_b", &encoded)).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{text}");
        let detail = Some(format!(
            "uid=0x00D000 comp=Motor idx=2 bank=bank_b bytes={}",
            library.len()
        ));
        let rows = audited(&server);
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert_eq!(
            rows[0],
            ("swap_library".to_string(), detail.clone(), "ok".to_string())
        );
        assert_eq!(
            (&rows[1].0, &rows[1].1),
            (&"swap_library".to_string(), &detail)
        );
        assert!(rows[1].2.starts_with("err: "), "{rows:?}");
    }

    /// @test On a telemetry-only link every route that commands the
    /// vehicle answers 501 and names the protocol, and none of the
    /// audited ones writes a row.
    #[tokio::test]
    async fn the_command_routes_answer_501_on_a_telemetry_only_link() {
        let server = Server::new(
            r#"
            [[targets]]
            name = "stream"
            host = "127.0.0.1"
            port = 9
            protocol = "ccsds-spp"
            carrier = "udp"
            listen_port = 0
            "#,
        );
        let swap = json!({ "component_name": "Motor", "content_base64": "AAAA" });
        for (label, request) in [
            (
                "noop",
                request(Method::POST, "/api/targets/target-0/noop", &[], None),
            ),
            (
                "health",
                request(Method::GET, "/api/targets/target-0/health", &[], None),
            ),
            (
                "restart",
                request(Method::POST, "/api/targets/target-0/restart", &[], None),
            ),
            (
                "library swap",
                request(
                    Method::POST,
                    "/api/targets/target-0/components/00D000/library",
                    &[],
                    Some(swap),
                ),
            ),
            (
                "staged digest",
                request(Method::GET, "/api/targets/target-0/tprm/staged", &[], None),
            ),
            (
                "staged verify",
                request(
                    Method::POST,
                    "/api/targets/target-0/params/00D000/verify",
                    &[],
                    None,
                ),
            ),
        ] {
            let (status, body) = server.call(request).await;
            assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "{label}: {body}");
            assert!(body.contains("ccsds-spp"), "{label}: {body}");
        }
        assert!(server.audit().is_empty());
    }
}
