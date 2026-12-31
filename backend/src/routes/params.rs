//! Tunable parameters: the read, the staged update with its verify, and
//! the vehicle's staged digest.

use std::net::SocketAddr;

use axum::extract::{ConnectInfo, Path, State};
use axum::http::StatusCode;
use axum::response::Json;
use serde::Deserialize;

use crate::core::aproto_client::AprotoClient;
use crate::core::config_manager::StructDictionary;
use crate::core::tprm;
use crate::core::transport::unsupported_op;
use crate::routes::param_encoding::{constraint_violations, encode_field};
use crate::{path_uid, record_audit, target_client, Actor, AppState};

/// List all components that have TUNABLE_PARAM structs (auto-discovered from struct dicts).
pub(crate) async fn list_tunable_components(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let st = state.read().await;
    let target = st
        .targets
        .get(&id)
        .ok_or((StatusCode::NOT_FOUND, format!("Target '{}' not found", id)))?;
    let dicts = target.struct_dicts.clone();
    drop(st);

    let mut components = Vec::new();
    for dict in dicts.components.values() {
        for (sname, sdef) in &dict.structs {
            if sdef.category == "TUNABLE_PARAM" && !sdef.fields.is_empty() {
                components.push(serde_json::json!({
                    "component": dict.component,
                    "struct_name": sname,
                    "size": sdef.size,
                    "field_count": sdef.fields.len(),
                }));
            }
        }
    }

    Ok(Json(
        serde_json::json!({ "tunable_components": components }),
    ))
}

/// Find the matching TUNABLE_PARAM struct for a component.
///
/// Strategy:
/// 1. If manifest provides a component name for this UID, find that
///    component's TUNABLE_PARAM struct (ignoring size -- dict may not
///    include alignment padding)
/// 2. Fall back to exact size match across all components
pub(crate) fn find_tunable_struct<'a>(
    dicts: &'a StructDictionary,
    data_len: usize,
    full_uid: u32,
    manifest: Option<&crate::core::config_manager::AppManifest>,
) -> Option<(&'a str, &'a str, &'a crate::core::config_manager::StructDef)> {
    // Exact join first: the manifest's dataFile stem names THE dict
    // for this uid. Name matching survives only for manifests
    // predating the field.
    if let Some(dict) = manifest
        .and_then(|m| m.dict_key_for(full_uid))
        .and_then(|key| dicts.components.get(&key))
    {
        let mut fallback: Option<(&str, &str, &crate::core::config_manager::StructDef)> = None;
        for (sname, sdef) in &dict.structs {
            if sdef.category == "TUNABLE_PARAM" && !sdef.fields.is_empty() {
                if sdef.size == data_len {
                    return Some((&dict.component, sname, sdef));
                }
                if fallback.is_none() {
                    fallback = Some((&dict.component, sname, sdef));
                }
            }
        }
        if fallback.is_some() {
            return fallback;
        }
    }

    // Map UID to component name from the manifest
    let component_name = manifest.and_then(|m| {
        m.components.iter().find_map(|c| {
            let uid_clean = c.full_uid.trim_start_matches("0x").trim_start_matches("0X");
            let uid = u32::from_str_radix(uid_clean, 16).ok()?;
            if uid == full_uid {
                Some(c.name.as_str())
            } else {
                None
            }
        })
    });

    // Legacy name-based match (manifests without dataFile)
    if let Some(name) = component_name {
        let bn = name.to_lowercase();
        for dict in dicts.components.values() {
            let dn = dict.component.to_lowercase();
            let dict_matches = dn == bn || dn.contains(&bn) || bn.contains(&dn);

            if dict_matches {
                // Prefer size-matched struct, fall back to any TUNABLE_PARAM
                let mut fallback: Option<(&str, &str, &crate::core::config_manager::StructDef)> =
                    None;
                for (sname, sdef) in &dict.structs {
                    if sdef.category == "TUNABLE_PARAM" && !sdef.fields.is_empty() {
                        if sdef.size == data_len {
                            return Some((&dict.component, sname, sdef)); // exact size match
                        }
                        if fallback.is_none() {
                            fallback = Some((&dict.component, sname, sdef));
                        }
                    }
                }
                if let Some(fb) = fallback {
                    return Some(fb);
                }
            }
        }
    }

    // Fallback: exact size match
    for dict in dicts.components.values() {
        for (sname, sdef) in &dict.structs {
            if sdef.category == "TUNABLE_PARAM" && sdef.size == data_len && !sdef.fields.is_empty()
            {
                return Some((&dict.component, sname, sdef));
            }
        }
    }
    None
}

pub(crate) async fn get_params(
    State(state): State<AppState>,
    Path((id, uid_str)): Path<(String, String)>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let (client, dicts, manifest) = {
        let st = state.read().await;
        let target = st
            .targets
            .get(&id)
            .ok_or((StatusCode::NOT_FOUND, format!("Target '{}' not found", id)))?;
        (
            target.client.clone(),
            target.struct_dicts.clone(),
            target.manifest.clone(),
        )
    };

    let full_uid = path_uid(&uid_str)?;

    // INSPECT TUNABLE_PARAM (category=1)
    let mut link = client.lock().await;
    let proto = link.protocol();
    let Some(cli) = link.aproto() else {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            unsupported_op("tunable inspect", proto),
        ));
    };
    let resp = cli
        .inspect(full_uid, 1, 0, 0)
        .await
        .map_err(|e| (StatusCode::BAD_GATEWAY, format!("{}", e)))?;

    if resp.status != 0 {
        return Err((
            StatusCode::BAD_GATEWAY,
            format!("INSPECT failed: {}", resp.status_name),
        ));
    }

    // Find matching struct definition
    let mut decoded = serde_json::json!({
        "fullUid": format!("0x{:06X}", full_uid),
        "category": "TUNABLE_PARAM",
        "raw_hex": hex::encode(&resp.extra),
        "raw_length": resp.extra.len(),
    });

    // Try variable-length decode first (header + N entries, e.g. Scheduler)
    // Only search within the component that owns this UID to avoid cross-component false matches
    let comp_name_for_uid = manifest.as_ref().and_then(|m| {
        m.components.iter().find_map(|c| {
            let uid_clean = c.full_uid.trim_start_matches("0x").trim_start_matches("0X");
            let uid = u32::from_str_radix(uid_clean, 16).ok()?;
            if uid == full_uid {
                Some(c.name.as_str())
            } else {
                None
            }
        })
    });
    if let Some((component, hdr_name, ent_name, fields)) =
        dicts.decode_variable_length_for("TUNABLE_PARAM", &resp.extra, comp_name_for_uid)
    {
        decoded["struct_name"] = serde_json::json!(format!("{} + {}[]", hdr_name, ent_name));
        decoded["component"] = serde_json::json!(component);
        decoded["fields"] = fields;
        decoded["variable_length"] = serde_json::json!(true);
    } else if let Some((component, struct_name, _sdef)) =
        find_tunable_struct(&dicts, resp.extra.len(), full_uid, manifest.as_deref())
    {
        // Single fixed-size struct
        if let Some(fields) = dicts.decode_payload(component, struct_name, &resp.extra) {
            decoded["struct_name"] = serde_json::json!(struct_name);
            decoded["component"] = serde_json::json!(component);
            decoded["fields"] = fields;
        }
    }

    Ok(Json(decoded))
}

#[derive(Deserialize)]
pub(crate) struct UpdateParamsRequest {
    /// Field values as JSON object (field_name -> value) -- flat params
    fields: serde_json::Map<String, serde_json::Value>,
    /// Entry array for variable-length TPRMs (header+entries)
    #[serde(default)]
    entries: Option<Vec<serde_json::Map<String, serde_json::Value>>>,
    /// Flag for variable-length mode
    #[serde(default)]
    variable_length: bool,
    /// Original binary as hex (from the initial read, avoids hidden INSPECT)
    #[serde(default)]
    raw_hex: Option<String>,
}

pub(crate) async fn update_params(
    State(state): State<AppState>,
    axum::Extension(actor): axum::Extension<Actor>,
    Path((id, uid_str)): Path<(String, String)>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Json(body): Json<UpdateParamsRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let (client, dicts, manifest, db_for_audit) = {
        let st = state.read().await;
        let target = st
            .targets
            .get(&id)
            .ok_or((StatusCode::NOT_FOUND, format!("Target '{}' not found", id)))?;
        (
            target.client.clone(),
            target.struct_dicts.clone(),
            target.manifest.clone(),
            st.db.clone(),
        )
    };

    let full_uid = path_uid(&uid_str)?;

    // Decode the original binary from the frontend (from the initial page
    // load). No hidden INSPECT -- the user sees what they're modifying.
    // Strict decode: this buffer becomes bytes written to the target, so
    // malformed hex must be a 400, never silently patched with zeros.
    let original_binary: Vec<u8> = match body.raw_hex.as_deref() {
        Some(h) => hex::decode(h)
            .map_err(|e| (StatusCode::BAD_REQUEST, format!("Invalid raw_hex: {}", e)))?,
        None => Vec::new(),
    };

    let mut struct_size = 0usize;
    let mut struct_fields = Vec::new();

    // Build binary TPRM from edited fields, and the layout hash of
    // whatever shape gets built (the hash describes the layout the
    // vehicle will read, so the branch that lays the bytes out also
    // computes it).
    let (binary, payload_layout_hash) = if body.variable_length {
        // Variable-length: find header + entry struct pair
        let comp_name = manifest.as_ref().and_then(|m| {
            m.components.iter().find_map(|c| {
                let uid_clean = c.full_uid.trim_start_matches("0x").trim_start_matches("0X");
                let uid = u32::from_str_radix(uid_clean, 16).ok()?;
                if uid == full_uid {
                    Some(c.name.as_str())
                } else {
                    None
                }
            })
        });

        // Find the two TUNABLE_PARAM structs (header = smaller, entry
        // = larger). Exact dataFile join narrows to THE dict when the
        // manifest carries it; the name hint survives for older
        // manifests.
        let exact_key = manifest.as_ref().and_then(|m| m.dict_key_for(full_uid));
        let search_dicts: Vec<&crate::core::config_manager::ComponentDict> = match &exact_key {
            Some(key) => dicts.components.get(key).into_iter().collect(),
            None => dicts.components.values().collect(),
        };
        // Each block with its dictionary's byte order.
        let mut tunable_structs: Vec<(&crate::core::config_manager::StructDef, bool)> = Vec::new();
        for dict in search_dicts {
            if exact_key.is_none() {
                if let Some(hint) = comp_name {
                    let dn = dict.component.to_lowercase();
                    let hn = hint.to_lowercase();
                    if dn != hn && !dn.contains(&hn) && !hn.contains(&dn) {
                        continue;
                    }
                }
            }
            for sdef in dict.structs.values() {
                if sdef.category == "TUNABLE_PARAM" && !sdef.fields.is_empty() && sdef.size > 0 {
                    tunable_structs.push((sdef, dict.big_endian()));
                }
            }
        }
        tunable_structs.sort_by_key(|(s, _)| s.size);

        if tunable_structs.len() < 2 {
            return Err((
                StatusCode::BAD_REQUEST,
                "Cannot find header+entry struct pair".to_string(),
            ));
        }

        let (hdr_struct, hdr_big_endian) = tunable_structs[0]; // smaller = header
        let (ent_struct, ent_big_endian) = tunable_structs[1]; // larger = entry
        let entries = body
            .entries
            .as_ref()
            .ok_or((StatusCode::BAD_REQUEST, "Missing entries".to_string()))?;

        let mut rail_violations =
            constraint_violations(&hdr_struct.fields, &body.fields, hdr_big_endian);
        if let Some(entries) = body.entries.as_ref() {
            for e in entries {
                rail_violations.extend(constraint_violations(
                    &ent_struct.fields,
                    e,
                    ent_big_endian,
                ));
            }
        }
        if !rail_violations.is_empty() {
            return Err((
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("Constraint violation(s): {}", rail_violations.join("; ")),
            ));
        }

        let total_size = hdr_struct.size + entries.len() * ent_struct.size;
        let mut buf = vec![0u8; total_size];
        let mut unencodable: Vec<String> = Vec::new();

        // Encode header
        for field in &hdr_struct.fields {
            if let Some(value) = body.fields.get(&field.name) {
                if let Err(reason) = encode_field(&mut buf, field, value, hdr_big_endian) {
                    unencodable.push(format!("{}: {}", field.name, reason));
                }
            }
        }

        // Encode each entry
        for (i, entry_fields) in entries.iter().enumerate() {
            let base = hdr_struct.size + i * ent_struct.size;
            for field in &ent_struct.fields {
                if let Some(value) = entry_fields.get(&field.name) {
                    let mut adjusted_field = field.clone();
                    adjusted_field.offset = base + field.offset;
                    if let Err(reason) =
                        encode_field(&mut buf, &adjusted_field, value, ent_big_endian)
                    {
                        unencodable.push(format!("entry[{}].{}: {}", i, field.name, reason));
                    }
                }
            }
        }
        if !unencodable.is_empty() {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("Cannot encode edited field(s): {}", unencodable.join("; ")),
            ));
        }

        // Variable-length layout hash, offset-aware form: header
        // leaves then each entry instance's leaves at ABSOLUTE
        // offsets, terminated by the total size -- entry-count
        // dependent by construction (contract-pinned by the
        // scheduler-shape vector).
        let entry_offsets: Vec<Vec<usize>> = (0..entries.len())
            .map(|i| {
                ent_struct
                    .fields
                    .iter()
                    .map(|f| hdr_struct.size + i * ent_struct.size + f.offset)
                    .collect()
            })
            .collect();
        let hash = tprm::layout_hash(
            tprm::dict_leaf_specs(&hdr_struct.fields).into_iter().chain(
                entry_offsets.iter().flat_map(|offs| {
                    tprm::dict_leaf_specs(&ent_struct.fields)
                        .into_iter()
                        .zip(offs.iter())
                        .map(|(mut leaf, &off)| {
                            leaf.offset = off;
                            leaf
                        })
                }),
            ),
            total_size,
        );

        (buf, hash)
    } else {
        // Flat: single struct
        let mut dict_hash: Option<u32> = None;
        let mut big_endian = false;
        if let Some((comp, _sname, sdef)) =
            find_tunable_struct(&dicts, original_binary.len(), full_uid, manifest.as_deref())
        {
            struct_size = sdef.size;
            big_endian = dicts.components.get(comp).is_some_and(|d| d.big_endian());
            // Expanded so nested fragments are editable leaf by leaf
            // (offsets payload-absolute; encode_field works unchanged).
            struct_fields = dicts
                .components
                .get(comp)
                .map(|d| crate::core::config_manager::expanded_fields(d, &sdef.fields, 0))
                .unwrap_or_else(|| sdef.fields.clone());
            dict_hash = sdef.layout_hash_u32();
        }

        if struct_size == 0 {
            return Err((
                StatusCode::BAD_REQUEST,
                format!(
                    "No matching TUNABLE_PARAM struct found for {} bytes",
                    original_binary.len()
                ),
            ));
        }

        let rail_violations = constraint_violations(&struct_fields, &body.fields, big_endian);
        if !rail_violations.is_empty() {
            return Err((
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("Constraint violation(s): {}", rail_violations.join("; ")),
            ));
        }

        // Start from the bytes the page read, which keep padding and any
        // field the request leaves out, then encode every field the
        // request carries over them. The console sends every field; one
        // given back as the read returned it (an 8-byte integer as its
        // exact decimal string) encodes to the bytes it was read from.
        let mut buf = if original_binary.len() == struct_size {
            original_binary.clone()
        } else {
            vec![0u8; struct_size]
        };
        let mut unencodable: Vec<String> = Vec::new();
        for field in &struct_fields {
            if let Some(value) = body.fields.get(&field.name) {
                if let Err(reason) = encode_field(&mut buf, field, value, big_endian) {
                    unencodable.push(format!("{}: {}", field.name, reason));
                }
            }
        }
        if !unencodable.is_empty() {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("Cannot encode edited field(s): {}", unencodable.join("; ")),
            ));
        }
        // Producer-stated hash when the dictionary exports one -- that
        // is the value the vehicle verifies. Otherwise recompute it from
        // the leaves, under the same canonical rule (a test holds the
        // recompute to the shipped dictionaries' exported hashes, except
        // structs that also list array elements as fields), and warn
        // that the dictionary carries none.
        let hash = dict_hash.unwrap_or_else(|| {
            tracing::warn!(
                "no layout_hash in dictionary for uid 0x{:06X}; recomputing from flattened fields",
                full_uid
            );
            tprm::layout_hash(tprm::dict_leaf_specs(&struct_fields), struct_size)
        });
        (buf, hash)
    };

    // Stamp the payload prelude: the vehicle verifies magic, version,
    // size, target uid, layout hash and body CRC before the payload
    // reaches a component, and rejects unstamped uploads. The layout
    // hash is the dictionary's exported one when it carries one, else
    // a recompute over the same dict fields that encoded the body
    // (dict declaration order is template emission order).
    let stamped = tprm::stamp_v4(full_uid, payload_layout_hash, &binary);

    // Upload and reload
    let detail = format!(
        "uid=0x{:06X} bytes={} stamped_bytes={} field_count={}",
        full_uid,
        binary.len(),
        stamped.len(),
        body.fields.len()
    );
    let ip_str = addr.ip().to_string();

    // Readback-capable vehicles get the staged flow: upload, cross-
    // check the staged bank's declared identity against what we sent,
    // run the vehicle's full verify, and only then apply. Anything
    // short of a verified payload never reaches RELOAD. Capability-off
    // targets keep the classic upload+reload path byte-for-byte.
    let readback = dicts.has_capability("readback");
    let mut link = client.lock().await;
    let proto = link.protocol();
    let Some(cli) = link.aproto() else {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            unsupported_op("tprm update", proto),
        ));
    };
    let result = if readback {
        staged_update_flow(cli, full_uid, &stamped).await
    } else {
        cli.update_tprm(full_uid, &stamped)
            .await
            .map(|resp| (resp, serde_json::Value::Null))
    };
    drop(link);

    match result {
        Ok((resp, staged_report)) => {
            let status = if resp.status == 0 {
                "ok".to_string()
            } else {
                format!("nak: {}", resp.status_name)
            };
            record_audit(
                &db_for_audit,
                &actor.0,
                "update_tprm",
                Some(&id),
                Some(&if readback {
                    format!("{} flow=staged-verify", detail)
                } else {
                    detail.clone()
                }),
                &status,
                Some(&ip_str),
            );
            let mut out = serde_json::json!({
                "status": resp.status,
                "status_name": resp.status_name,
                "fullUid": format!("0x{:06X}", full_uid),
                "uploaded_bytes": binary.len(),
                "queued": resp.queued,
            });
            if !staged_report.is_null() {
                out["staged"] = staged_report;
            }
            // A RELOAD refusal carries the TprmPayloadCheck verdict in
            // the extra: decode it so the operator reads a named
            // reason, never a bare status number.
            if resp.status == tprm::LOAD_FAILED && !resp.extra.is_empty() {
                out["reload_verdict"] = serde_json::json!(tprm::payload_check_name(resp.extra[0]));
            }
            Ok(Json(out))
        }
        Err(e) => {
            let err_msg = format!("{}", e);
            record_audit(
                &db_for_audit,
                &actor.0,
                "update_tprm",
                Some(&id),
                Some(&detail),
                &format!("err: {}", err_msg),
                Some(&ip_str),
            );
            Err((StatusCode::BAD_GATEWAY, err_msg))
        }
    }
}

/// The verify-before-apply pipeline for readback-capable targets.
/// Returns the terminal RELOAD response plus a step-by-step report,
/// or the stopping step's response with the report explaining where
/// and why the pipeline stopped (active bytes untouched).
pub(crate) async fn staged_update_flow(
    cli: &mut AprotoClient,
    full_uid: u32,
    stamped: &[u8],
) -> Result<
    (crate::protocol::aproto::AckResponse, serde_json::Value),
    crate::core::aproto_client::ClientError,
> {
    use crate::protocol::aproto;

    // Our own prelude is the intent the vehicle must echo back. The
    // caller guarded the protocol: only the APROTO family stages TPRM.
    let (sent_prelude, _) = tprm::parse_v4(stamped).expect("stamp_v4 output always parses");

    // A stop is the stopping step's response named by its reason, and
    // never reads as success: a step the vehicle answered with SUCCESS
    // stops as LOAD_FAILED (nothing was loaded). The report carries
    // the step's details, so the extra is dropped and no step's payload
    // can read as a RELOAD verdict.
    let stop = |step: aproto::AckResponse, reason: &str| aproto::AckResponse {
        status: tprm::stop_status(step.status),
        status_name: reason.to_string(),
        extra: Vec::new(),
        ..step
    };

    // 1. Stage (no reload).
    let up = cli.stage_tprm(full_uid, stamped).await?;
    if up.status != 0 {
        return Ok((
            up,
            serde_json::json!({ "step": "stage", "outcome": "upload refused" }),
        ));
    }

    // 2. Digest cross-check: the row declaring our uid must declare
    // exactly the identity we sent (layout hash, payload CRC) under an
    // OK header verdict.
    let rb = cli
        .send_command(0x000000, tprm::OP_READBACK_TPRM, &[])
        .await?;
    let row = match tprm::parse_readback_page(&rb.extra) {
        Ok(page) => page.rows.into_iter().find(|r| r.full_uid == full_uid),
        Err(_) => None,
    };
    let staged = tprm::judge_staged_row(row.as_ref(), &sent_prelude);
    let readback_report = |outcome: &str| {
        serde_json::json!({
            "step": "readback",
            "outcome": outcome,
            "sent_layout_hash": format!("0x{:08X}", sent_prelude.layout_hash),
            "sent_payload_crc": format!("0x{:08X}", sent_prelude.payload_crc),
            "staged_row": row,
        })
    };
    match staged {
        tprm::StagedRow::Refused(verdict) => {
            let report = readback_report("vehicle refused the staged prelude");
            return Ok((stop(rb, tprm::payload_check_name(verdict)), report));
        }
        tprm::StagedRow::Differs => {
            let report = readback_report("staged bytes do not match intent");
            return Ok((stop(rb, "READBACK_MISMATCH"), report));
        }
        // An unattributed file goes on to VERIFY, which addresses the
        // staged file by uid and names a fault the digest could not;
        // it never reaches apply (below).
        tprm::StagedRow::Matches | tprm::StagedRow::Unattributed => {}
    }

    // 3. Vehicle-side verify (full ingest checks, no apply).
    let vr = cli
        .send_command(0x000000, tprm::OP_VERIFY_TPRM, &full_uid.to_le_bytes())
        .await?;
    let verdict = tprm::parse_verify_verdict(&vr.extra).ok();
    let verdict_ok = vr.status == 0 && verdict.as_ref().is_some_and(|v| v.ok);
    if !verdict_ok {
        let reason = verdict
            .as_ref()
            .map(|v| v.verdict_name.to_string())
            .unwrap_or_else(|| vr.status_name.clone());
        let report = serde_json::json!({
            "step": "verify",
            "outcome": "vehicle verify refused",
            "verdict": verdict,
        });
        return Ok((stop(vr, &reason), report));
    }
    if staged == tprm::StagedRow::Unattributed {
        let report = readback_report("no staged row declares this uid");
        return Ok((stop(rb, "READBACK_MISMATCH"), report));
    }

    // 4. Apply.
    let resp = cli.reload_tprm(full_uid).await?;
    let report = serde_json::json!({
        "step": "applied",
        "readback": "match",
        "verify": "OK",
    });
    Ok((resp, report))
}

/// Staged-bank digest: what the vehicle's inactive TPRM bank declares
/// (identity + header verdict per file), for the verify-before-apply
/// UI and for diffing staged state against intent.
pub(crate) async fn tprm_staged_digest(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let (client, _db) = target_client(&state, &id).await?;
    let mut link = client.lock().await;
    let proto = link.protocol();
    let Some(cli) = link.aproto() else {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            unsupported_op("tprm readback", proto),
        ));
    };
    let resp = cli
        .send_command(0x000000, tprm::OP_READBACK_TPRM, &[])
        .await
        .map_err(|e| (StatusCode::BAD_GATEWAY, format!("{}", e)))?;
    drop(link);
    if resp.status != 0 {
        return Err((
            StatusCode::BAD_GATEWAY,
            format!("READBACK_TPRM refused: {}", resp.status_name),
        ));
    }
    let page = tprm::parse_readback_page(&resp.extra)
        .map_err(|e| (StatusCode::BAD_GATEWAY, format!("digest parse: {}", e)))?;
    Ok(Json(serde_json::json!({
        "total": page.total,
        "first": page.first,
        "rows": page.rows.iter().map(|r| serde_json::json!({
            "fullUid": format!("0x{:06X}", r.full_uid),
            "layout_hash": format!("0x{:08X}", r.layout_hash),
            "payload_crc": format!("0x{:08X}", r.payload_crc),
            "verdict": r.verdict,
            "verdict_name": r.verdict_name,
        })).collect::<Vec<_>>(),
    })))
}

/// Vehicle-side verify of one component's staged payload, no apply.
pub(crate) async fn tprm_verify_staged(
    State(state): State<AppState>,
    Path((id, uid_str)): Path<(String, String)>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let full_uid = path_uid(&uid_str)?;
    let (client, _db) = target_client(&state, &id).await?;
    let mut link = client.lock().await;
    let proto = link.protocol();
    let Some(cli) = link.aproto() else {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            unsupported_op("tprm verify", proto),
        ));
    };
    let resp = cli
        .send_command(0x000000, tprm::OP_VERIFY_TPRM, &full_uid.to_le_bytes())
        .await
        .map_err(|e| (StatusCode::BAD_GATEWAY, format!("{}", e)))?;
    drop(link);
    if resp.status != 0 {
        return Ok(Json(serde_json::json!({
            "fullUid": format!("0x{:06X}", full_uid),
            "ok": false,
            "status": resp.status,
            "status_name": resp.status_name,
        })));
    }
    let v = tprm::parse_verify_verdict(&resp.extra)
        .map_err(|e| (StatusCode::BAD_GATEWAY, format!("verdict parse: {}", e)))?;
    Ok(Json(serde_json::json!({
        "fullUid": format!("0x{:06X}", full_uid),
        "ok": v.ok,
        "verdict": v.verdict,
        "verdict_name": v.verdict_name,
        "declared_layout_hash": format!("0x{:08X}", v.declared_layout_hash),
        "declared_payload_crc": format!("0x{:08X}", v.declared_payload_crc),
    })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::*;

    use std::collections::HashMap;

    use axum::http::Method;
    use serde_json::json;

    use crate::core::config_manager::ComponentDict;
    use crate::protocol;

    /// @test A tunable update carrying a value its field cannot hold
    /// fails before anything is sent: a 400 naming the field, the value
    /// and the range, and no update reaches the link, so none is
    /// audited. The same update in range goes on to the upload, which
    /// the unconnected link refuses.
    #[tokio::test]
    async fn an_unholdable_tunable_fails_the_update_before_any_upload() {
        let server = Server::with_dicts(APEX_TARGET, tunable_dicts());
        let update = |level: i64| {
            json!({
                "fields": { "level": level, "enabled": 1, "trim": -5 },
                "raw_hex": "00000000",
            })
        };
        let uri = "/api/targets/target-0/params/00D000/update";

        let (status, body) = server.post(uri, update(300)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(
            body.contains("level: 300 is outside uint8's range 0..=255"),
            "{body}"
        );
        assert!(server.audit().is_empty(), "the update reached the link");

        let (status, body) = server.post(uri, update(200)).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
        let audit = server.audit();
        assert_eq!(audit.len(), 1);
        assert_eq!(
            (audit[0].action.as_str(), audit[0].status.as_str()),
            ("update_tprm", "err: not connected")
        );
    }

    /// @test An unedited Apply of the shipped SpecProtoMax tunable block
    /// (float, string and integer arrays, a bounded string, scalars of
    /// every width) is accepted: every field goes back as the read
    /// returned it, and the update goes on to the upload, which the
    /// unconnected link refuses.
    #[tokio::test]
    async fn an_unedited_apply_of_the_shipped_spec_block_goes_to_the_upload() {
        let text = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../targets/sil-ops-demo/structs/SpecProtoMax.json"
        ))
        .unwrap();
        let dict: ComponentDict = serde_json::from_str(&text).unwrap();
        let dicts = StructDictionary {
            components: HashMap::from([(dict.component.clone(), dict)]),
        };
        let mut raw = vec![0u8; 80];
        raw[0..8].copy_from_slice(&2.5f64.to_le_bytes());
        raw[24..28].copy_from_slice(&0.5f32.to_le_bytes());
        for (i, tap) in [1.5f32, -2.0, 0.25].iter().enumerate() {
            raw[36 + 4 * i..40 + 4 * i].copy_from_slice(&tap.to_le_bytes());
        }
        raw[52..55].copy_from_slice(b"abc");
        raw[60..62].copy_from_slice(b"ab");
        raw[64] = b'c';
        raw[68..72].copy_from_slice(&[1, 2, 3, 4]);
        raw[72] = 50;
        raw[73] = (-3i8) as u8;
        raw[74] = 1;
        let fields = dicts
            .decode_payload("SpecProtoMax", "SpecProtoMaxTunableParams", &raw)
            .unwrap();

        let server = Server::with_dicts(APEX_TARGET, dicts);
        let (status, body) = server
            .post(
                "/api/targets/target-0/params/00D000/update",
                json!({ "fields": fields, "raw_hex": hex::encode(&raw) }),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
        let audit = server.audit();
        assert_eq!(
            (audit[0].action.as_str(), audit[0].status.as_str()),
            ("update_tprm", "err: not connected")
        );
    }

    /// The tunable payload one upload carried: its FILE_CHUNK payloads
    /// joined, each without its two-byte index, then past the v4
    /// prelude.
    fn uploaded_payload(sent: &SentCommands) -> Vec<u8> {
        let stamped: Vec<u8> = sent
            .lock()
            .unwrap()
            .iter()
            .filter(|(opcode, _)| *opcode == protocol::aproto::FILE_CHUNK)
            .flat_map(|(_, payload)| payload[2..].to_vec())
            .collect();
        tprm::parse_v4(&stamped).unwrap().1.to_vec()
    }

    /// @test 8-byte integers keep every bit from the vehicle through the
    /// console and back, in either byte order. The read of the shipped
    /// SpecMatrix block gives iWide = 2^53 + 1 and uWide = 2^64 - 1 as
    /// decimal strings in its JSON text, which a browser's JSON keeps
    /// (it rounds a number past 2^53), and the console's unedited Apply,
    /// that read sent back as JSON text, uploads the block's own bytes:
    /// iWide's 0100000000002000 little-endian. Edits written as decimal
    /// strings, 0x strings and JSON integers upload exactly at the signed
    /// limits and 2^53 + 1. A value past its type, a fraction, an
    /// exponent and a hex-bytes string fail with 400 naming the field,
    /// and nothing reaches the vehicle.
    #[tokio::test]
    async fn eight_byte_tunables_cross_the_read_and_the_update_exactly() {
        let shipped = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../targets/sil-ops-demo/structs/SpecMatrix.json"
        ))
        .unwrap();
        let read_uri = "/api/targets/target-0/params/00D000";
        let update_uri = "/api/targets/target-0/params/00D000/update";
        for (byte_order, big_endian) in [(None, false), (Some("be"), true)] {
            let mut dict: ComponentDict = serde_json::from_str(&shipped).unwrap();
            dict.byte_order = byte_order.map(str::to_string);
            let dicts = StructDictionary {
                components: HashMap::from([(dict.component.clone(), dict)]),
            };
            // A value's bytes in this dictionary's order.
            let ordered = |le: [u8; 8]| {
                let mut bytes = le.to_vec();
                if big_endian {
                    bytes.reverse();
                }
                bytes
            };
            // SpecMatrixTunableParams: iWide int64 at 0, uWide uint64 at
            // 8, precise double at 16, the rest left zero.
            let mut block = vec![0u8; 80];
            block[0..8].copy_from_slice(&ordered(9_007_199_254_740_993i64.to_le_bytes()));
            block[8..16].copy_from_slice(&ordered(u64::MAX.to_le_bytes()));
            block[16..24].copy_from_slice(&ordered(2.5f64.to_le_bytes()));
            let raw_hex = hex::encode(&block);

            let (vehicle, sent) = fake_vehicle(block.clone()).await;
            let server = Server::with_dicts(APEX_TARGET, dicts);
            let link = server.link("target-0").await;
            link.lock()
                .await
                .connect(&vehicle.ip().to_string(), vehicle.port())
                .await
                .unwrap();

            let (status, read) = server.get(read_uri).await;
            assert_eq!(status, StatusCode::OK, "{read}");
            assert!(
                read.contains(r#""iWide":"9007199254740993""#)
                    && read.contains(r#""uWide":"18446744073709551615""#),
                "{byte_order:?}: {read}"
            );

            // The console's unedited Apply: the read's fields and bytes,
            // back as JSON text.
            let read: serde_json::Value = serde_json::from_str(&read).unwrap();
            let unedited = json!({ "fields": read["fields"], "raw_hex": read["raw_hex"] });
            sent.lock().unwrap().clear();
            let (status, body) = server.post_text(update_uri, &unedited.to_string()).await;
            assert_eq!(status, StatusCode::OK, "{byte_order:?}: {body}");
            let payload = uploaded_payload(&sent);
            assert_eq!(hex::encode(&payload), raw_hex, "{byte_order:?}: unedited");
            if !big_endian {
                assert_eq!(hex::encode(&payload[..8]), "0100000000002000");
            }

            for (fields, i_wide, u_wide) in [
                (
                    r#""iWide":"-9007199254740993","uWide":"0xFFFFFFFFFFFFFFFF""#,
                    -9_007_199_254_740_993i64,
                    u64::MAX,
                ),
                (
                    r#""iWide":9223372036854775807,"uWide":9007199254740993"#,
                    i64::MAX,
                    9_007_199_254_740_993,
                ),
                (
                    r#""iWide":"-9223372036854775808","uWide":"0x20000000000001""#,
                    i64::MIN,
                    9_007_199_254_740_993,
                ),
            ] {
                sent.lock().unwrap().clear();
                let text = format!(r#"{{"fields":{{{fields}}},"raw_hex":"{raw_hex}"}}"#);
                let (status, body) = server.post_text(update_uri, &text).await;
                assert_eq!(status, StatusCode::OK, "{byte_order:?} {fields}: {body}");
                let mut want = block.clone();
                want[0..8].copy_from_slice(&ordered(i_wide.to_le_bytes()));
                want[8..16].copy_from_slice(&ordered(u_wide.to_le_bytes()));
                assert_eq!(uploaded_payload(&sent), want, "{byte_order:?} {fields}");
            }

            for (fields, refusal) in [
                (
                    r#""iWide":"9223372036854775808""#,
                    r#"iWide: "9223372036854775808" is outside int64's range"#,
                ),
                (
                    r#""uWide":"18446744073709551616""#,
                    r#"uWide: "18446744073709551616" is outside uint64's range"#,
                ),
                (r#""uWide":-1"#, "uWide: -1 is outside uint64's range"),
                (r#""iWide":1.5"#, "iWide: 1.5 is not an integer"),
                (r#""iWide":"1e3""#, r#"iWide: "1e3" is not an integer"#),
                (
                    r#""uWide":"ffffffffffffffff""#,
                    r#"uWide: "ffffffffffffffff" is not an integer"#,
                ),
            ] {
                sent.lock().unwrap().clear();
                let text = format!(r#"{{"fields":{{{fields}}},"raw_hex":"{raw_hex}"}}"#);
                let (status, body) = server.post_text(update_uri, &text).await;
                assert_eq!(
                    status,
                    StatusCode::BAD_REQUEST,
                    "{byte_order:?} {fields}: {body}"
                );
                assert!(body.contains(refusal), "{byte_order:?} {fields}: {body}");
                assert!(
                    sent.lock().unwrap().is_empty(),
                    "{byte_order:?} {fields}: reached the vehicle"
                );
            }
            link.lock().await.disconnect();
        }
    }

    /// The text of the object or array `key` holds in JSON text, as it
    /// stands: what a client that keeps a read's values sends back,
    /// never parsed on the way.
    fn member_text<'a>(json: &'a str, key: &str) -> &'a str {
        let start = json.find(&format!("\"{key}\":")).unwrap() + key.len() + 3;
        let (mut depth, mut in_string, mut escaped) = (0, false, false);
        for (i, c) in json[start..].char_indices() {
            if in_string {
                match c {
                    _ if escaped => escaped = false,
                    '\\' => escaped = true,
                    '"' => in_string = false,
                    _ => {}
                }
                continue;
            }
            match c {
                '"' => in_string = true,
                '{' | '[' => depth += 1,
                '}' | ']' => {
                    depth -= 1;
                    if depth == 0 {
                        return &json[start..=start + i];
                    }
                }
                _ => {}
            }
        }
        panic!("{key}: no object or array in {json}");
    }

    /// @test An unedited Apply writes every field back byte for byte,
    /// in either byte order, read and sent through the real router as
    /// JSON text. The read's text goes back unparsed, as a client that
    /// keeps the read's values sends it, so a change could only come
    /// from the server's own reading of its numbers. One flat block
    /// holds a field of every kind the read distinguishes: unsigned and
    /// signed integers of each width (8-byte ones as decimal text), a
    /// bool, float32 values whose f64 text runs to 17 digits (0.1, the
    /// smallest subnormal, the maximum), doubles that a parse correct
    /// only to within a unit in the last place reads off by one
    /// (0.23217103109965914 among them), both float spellings, negative
    /// zero and non-finite floats, a string with bytes after its NUL,
    /// numeric and string arrays, an odd width, an opaque blob, the
    /// leaves of a nested fragment, and a byte no field covers. A header
    /// + entries block of doubles, float32s and int64s does the same.
    #[tokio::test]
    async fn an_unedited_apply_writes_every_field_back_byte_for_byte() {
        let read_uri = "/api/targets/target-0/params/00D000";
        let update_uri = "/api/targets/target-0/params/00D000/update";
        // Doubles serde_json's default float parsing reads back one unit
        // in the last place off.
        let doubles: [f64; 5] = [
            0.23217103109965914,
            1.0715660391465826e-75,
            -1.603964615428183e143,
            -1.81996730402717e-179,
            1.5860846119992697e-265,
        ];
        let mut changed: Vec<String> = Vec::new();
        let flat_fields = json!([
            { "name": "u8", "type": "uint", "offset": 0, "size": 1 },
            { "name": "u16", "type": "uint", "offset": 1, "size": 2 },
            { "name": "u32", "type": "uint", "offset": 3, "size": 4 },
            { "name": "u64", "type": "uint", "offset": 7, "size": 8 },
            { "name": "i8", "type": "int", "offset": 15, "size": 1 },
            { "name": "i16", "type": "int", "offset": 16, "size": 2 },
            { "name": "i32", "type": "int", "offset": 18, "size": 4 },
            { "name": "i64", "type": "int", "offset": 22, "size": 8 },
            { "name": "flag", "type": "bool", "offset": 30, "size": 1 },
            { "name": "tenth", "type": "float", "offset": 32, "size": 4 },
            { "name": "least", "type": "float", "offset": 36, "size": 4 },
            { "name": "most", "type": "float", "offset": 40, "size": 4 },
            { "name": "nought", "type": "float", "offset": 44, "size": 4 },
            { "name": "nan", "type": "float", "offset": 48, "size": 4 },
            { "name": "gain", "type": "float", "offset": 52, "size": 8 },
            { "name": "tiny", "type": "float", "offset": 60, "size": 8 },
            { "name": "vast", "type": "double", "offset": 68, "size": 8 },
            { "name": "nil", "type": "double", "offset": 76, "size": 8 },
            { "name": "inf", "type": "double", "offset": 84, "size": 8 },
            { "name": "tag", "type": "string", "offset": 92, "size": 6 },
            { "name": "taps", "type": "array", "offset": 98, "size": 8,
              "element_type": "float", "dims": [2] },
            { "name": "names", "type": "array", "offset": 106, "size": 8,
              "element_type": "string", "dims": [2] },
            { "name": "odd", "type": "uint", "offset": 114, "size": 3 },
            { "name": "blob", "type": "nested", "offset": 117, "size": 5 },
            { "name": "pair", "type": "nested", "offset": 122, "size": 20, "struct": "Pair" },
        ]);
        for (byte_order, big_endian) in [(None, false), (Some("be"), true)] {
            // A value's bytes in this dictionary's order.
            let ordered = |le: &[u8]| {
                let mut bytes = le.to_vec();
                if big_endian {
                    bytes.reverse();
                }
                bytes
            };
            let mut block = vec![200u8];
            for le in [
                &0xBEEFu16.to_le_bytes()[..],
                &0xDEAD_BEEFu32.to_le_bytes(),
                &9_007_199_254_740_993u64.to_le_bytes(),
                &(-5i8).to_le_bytes(),
                &(-300i16).to_le_bytes(),
                &(-70_000i32).to_le_bytes(),
                &(-9_007_199_254_740_993i64).to_le_bytes(),
            ] {
                block.extend(ordered(le));
            }
            block.extend([1, 0x5A]);
            for v in [0.1f32, f32::from_bits(1), f32::MAX, -0.0, f32::NAN] {
                block.extend(ordered(&v.to_le_bytes()));
            }
            for v in [doubles[0], doubles[1], doubles[2], -0.0, f64::INFINITY] {
                block.extend(ordered(&v.to_le_bytes()));
            }
            block.extend(b"ab\0\x7f\x01\x02");
            block.extend(ordered(&1.5f32.to_le_bytes()));
            block.extend(ordered(&(-2.0f32).to_le_bytes()));
            block.extend(b"x\0\0\0yz\0\0");
            block.extend([1, 2, 3, 9, 8, 7, 6, 5]);
            for (lo, d) in [(0x0102u16, doubles[3]), (0x0304, doubles[4])] {
                block.extend(ordered(&lo.to_le_bytes()));
                block.extend(ordered(&d.to_le_bytes()));
            }
            assert_eq!(block.len(), 142);
            let dict: ComponentDict = serde_json::from_value(json!({
                "component": "Mix",
                "byte_order": byte_order,
                "structs": {
                    "MixParams": { "category": "TUNABLE_PARAM", "size": 142, "fields": flat_fields },
                    "Pair": { "category": "STRUCT", "size": 10, "fields": [
                        { "name": "lo", "type": "uint", "offset": 0, "size": 2 },
                        { "name": "d", "type": "float", "offset": 2, "size": 8 },
                    ]},
                },
            }))
            .unwrap();
            let leaves = crate::core::config_manager::expanded_fields(
                &dict,
                &dict.structs["MixParams"].fields,
                0,
            );
            let dicts = StructDictionary {
                components: HashMap::from([("Mix".to_string(), dict)]),
            };

            let (vehicle, sent) = fake_vehicle(block.clone()).await;
            let server = Server::with_dicts(APEX_TARGET, dicts);
            let link = server.link("target-0").await;
            link.lock()
                .await
                .connect(&vehicle.ip().to_string(), vehicle.port())
                .await
                .unwrap();
            let (status, read) = server.get(read_uri).await;
            assert_eq!(status, StatusCode::OK, "{read}");
            assert!(read.contains("\"gain\":0.23217103109965914"), "{read}");
            sent.lock().unwrap().clear();
            let unedited = format!(
                r#"{{"fields":{},"raw_hex":"{}"}}"#,
                member_text(&read, "fields"),
                hex::encode(&block)
            );
            let (status, body) = server.post_text(update_uri, &unedited).await;
            assert_eq!(status, StatusCode::OK, "{byte_order:?}: {body}");
            let payload = uploaded_payload(&sent);
            changed.extend(
                leaves
                    .iter()
                    .map(|f| (f.name.as_str(), f.offset..f.offset + f.size))
                    .chain([("(no field)", 31..32)])
                    .filter(|(_, at)| payload[at.clone()] != block[at.clone()])
                    .map(|(name, at)| {
                        format!(
                            "{byte_order:?} {name}: wrote {} for {}",
                            hex::encode(&payload[at.clone()]),
                            hex::encode(&block[at])
                        )
                    }),
            );
            link.lock().await.disconnect();

            // A header + entries block: a uint16 count, then entries of
            // a double, a float32 and an int64.
            let mut table = ordered(&2u16.to_le_bytes());
            for (d, f, w) in [
                (doubles[0], 0.1f32, -9_007_199_254_740_993i64),
                (doubles[2], f32::MAX, i64::MAX),
            ] {
                table.extend(ordered(&d.to_le_bytes()));
                table.extend(ordered(&f.to_le_bytes()));
                table.extend(ordered(&w.to_le_bytes()));
            }
            let dict: ComponentDict = serde_json::from_value(json!({
                "component": "Table",
                "byte_order": byte_order,
                "structs": {
                    "TableHeader": { "category": "TUNABLE_PARAM", "size": 2, "fields": [
                        { "name": "n", "type": "uint", "offset": 0, "size": 2 },
                    ]},
                    "TableEntry": { "category": "TUNABLE_PARAM", "size": 20, "fields": [
                        { "name": "d", "type": "float", "offset": 0, "size": 8 },
                        { "name": "f", "type": "float", "offset": 8, "size": 4 },
                        { "name": "w", "type": "int", "offset": 12, "size": 8 },
                    ]},
                },
            }))
            .unwrap();
            let dicts = StructDictionary {
                components: HashMap::from([("Table".to_string(), dict)]),
            };
            let (vehicle, sent) = fake_vehicle(table.clone()).await;
            let server = Server::with_dicts(APEX_TARGET, dicts);
            let link = server.link("target-0").await;
            link.lock()
                .await
                .connect(&vehicle.ip().to_string(), vehicle.port())
                .await
                .unwrap();
            let (status, read) = server.get(read_uri).await;
            assert_eq!(status, StatusCode::OK, "{read}");
            assert!(read.contains(r#""variable_length":true"#), "{read}");
            let fields = member_text(&read, "fields");
            sent.lock().unwrap().clear();
            let unedited = format!(
                r#"{{"fields":{},"entries":{},"variable_length":true,"raw_hex":"{}"}}"#,
                member_text(fields, "header"),
                member_text(fields, "entries"),
                hex::encode(&table)
            );
            let (status, body) = server.post_text(update_uri, &unedited).await;
            assert_eq!(status, StatusCode::OK, "{byte_order:?}: {body}");
            let payload = uploaded_payload(&sent);
            for (i, at) in [0..2, 2..10, 10..14, 14..22, 22..30, 30..34, 34..42]
                .into_iter()
                .enumerate()
            {
                if payload[at.clone()] != table[at.clone()] {
                    changed.push(format!(
                        "{byte_order:?} table bytes {at:?} (part {i}): wrote {} for {}",
                        hex::encode(&payload[at.clone()]),
                        hex::encode(&table[at.clone()])
                    ));
                }
            }
            link.lock().await.disconnect();
        }
        assert!(changed.is_empty(), "changed: {changed:#?}");
    }

    /// @test The rails judge a field sent as the hex of its bytes by the
    /// value those bytes hold, through the real router: 11.0's hex on a
    /// double with max 10, the hex of +inf there, and a uint64 array's
    /// hex holding 2^64 - 1 under max 100 are each refused with 422
    /// naming the field, and nothing reaches the vehicle, as their JSON
    /// forms (11, [101, 1]) are. Hex forms inside the rails upload.
    #[tokio::test]
    async fn the_rails_judge_a_field_sent_as_its_hex() {
        let dict: ComponentDict = serde_json::from_value(json!({
            "component": "Rails",
            "structs": { "RailsParams": { "category": "TUNABLE_PARAM", "size": 24, "fields": [
                { "name": "d", "type": "double", "offset": 0, "size": 8,
                  "constraints": { "max": 10 } },
                { "name": "list", "type": "array", "offset": 8, "size": 16,
                  "element_type": "uint", "dims": [2], "constraints": { "max": 100 } },
            ]}},
        }))
        .unwrap();
        let dicts = StructDictionary {
            components: HashMap::from([("Rails".to_string(), dict)]),
        };
        let mut block = 1.0f64.to_le_bytes().to_vec();
        block.extend(1u64.to_le_bytes());
        block.extend(2u64.to_le_bytes());
        let raw_hex = hex::encode(&block);
        let (vehicle, sent) = fake_vehicle(block).await;
        let server = Server::with_dicts(APEX_TARGET, dicts);
        let link = server.link("target-0").await;
        link.lock()
            .await
            .connect(&vehicle.ip().to_string(), vehicle.port())
            .await
            .unwrap();
        let uri = "/api/targets/target-0/params/00D000/update";
        let update = |fields: &str| format!(r#"{{"fields":{{{fields}}},"raw_hex":"{raw_hex}"}}"#);
        let mut wrong = Vec::new();

        for (fields, refusal) in [
            (r#""d":"0000000000002640""#, "d: 11 above max 10"),
            (
                r#""d":"000000000000f07f""#,
                "d: inf is not finite, so outside the rails",
            ),
            (
                r#""list":"ffffffffffffffff0100000000000000""#,
                "list: 18446744073709551615 above max 100",
            ),
            (r#""d":11"#, "d: 11 above max 10"),
            (r#""list":[101,1]"#, "list: 101 above max 100"),
        ] {
            sent.lock().unwrap().clear();
            let (status, body) = server.post_text(uri, &update(fields)).await;
            let reached = !sent.lock().unwrap().is_empty();
            let want = format!("Constraint violation(s): {refusal}");
            if (status, body.as_str(), reached)
                != (StatusCode::UNPROCESSABLE_ENTITY, want.as_str(), false)
            {
                wrong.push(format!(
                    "{fields}: {status} {body} (reached the vehicle: {reached})"
                ));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");

        sent.lock().unwrap().clear();
        let inside = r#""d":"0000000000002440","list":"64000000000000000100000000000000""#;
        let (status, body) = server.post_text(uri, &update(inside)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let mut want = 10.0f64.to_le_bytes().to_vec();
        want.extend(100u64.to_le_bytes());
        want.extend(1u64.to_le_bytes());
        assert_eq!(uploaded_payload(&sent), want);
        link.lock().await.disconnect();
    }

    /// @test Every railed tunable block the shipped dictionaries define
    /// applies unedited: filled with each field's dictionary value, read
    /// through the router and sent back as the read's JSON text, its hex
    /// forms included, each passes its rails and uploads its own bytes.
    #[tokio::test]
    async fn every_railed_shipped_block_applies_unedited() {
        let targets = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../targets");
        let mut seen = std::collections::HashSet::new();
        let mut blocks = Vec::new();
        let mut dirs: Vec<_> = std::fs::read_dir(&targets)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .collect();
        dirs.sort();
        for dir in dirs {
            let Ok(files) = std::fs::read_dir(dir.join("structs")) else {
                continue;
            };
            let mut files: Vec<_> = files.flatten().map(|e| e.path()).collect();
            files.sort();
            for path in files {
                let Ok(dict) = serde_json::from_str::<ComponentDict>(
                    &std::fs::read_to_string(&path).unwrap_or_default(),
                ) else {
                    continue;
                };
                for (name, sdef) in &dict.structs {
                    let railed = sdef.fields.iter().any(|f| f.constraints.is_some());
                    let key = (
                        dict.component.clone(),
                        name.clone(),
                        serde_json::to_string(&sdef.fields).unwrap(),
                    );
                    if sdef.category == "TUNABLE_PARAM" && railed && seen.insert(key) {
                        blocks.push((dict.clone(), name.clone()));
                    }
                }
            }
        }
        assert!(!blocks.is_empty(), "no railed shipped block found");

        let uri = "/api/targets/target-0/params/00D000";
        let mut refused = Vec::new();
        for (mut dict, name) in blocks {
            // This block and the fragments it nests, nothing a read could
            // pair it with.
            dict.structs
                .retain(|n, s| *n == name || s.category != "TUNABLE_PARAM");
            let sdef = &dict.structs[&name];
            let mut block = vec![0u8; sdef.size];
            for field in crate::core::config_manager::expanded_fields(&dict, &sdef.fields, 0) {
                if !field.value.is_null() {
                    let _ = encode_field(&mut block, &field, &field.value, dict.big_endian());
                }
            }
            let component = dict.component.clone();
            let dicts = StructDictionary {
                components: HashMap::from([(component.clone(), dict)]),
            };
            let (vehicle, sent) = fake_vehicle(block.clone()).await;
            let server = Server::with_dicts(APEX_TARGET, dicts);
            let link = server.link("target-0").await;
            link.lock()
                .await
                .connect(&vehicle.ip().to_string(), vehicle.port())
                .await
                .unwrap();
            let (status, read) = server.get(uri).await;
            assert_eq!(status, StatusCode::OK, "{component} {name}: {read}");
            sent.lock().unwrap().clear();
            let unedited = format!(
                r#"{{"fields":{},"raw_hex":"{}"}}"#,
                member_text(&read, "fields"),
                hex::encode(&block)
            );
            let (status, body) = server.post_text(&format!("{uri}/update"), &unedited).await;
            if status != StatusCode::OK {
                refused.push(format!("{component} {name}: {status} {body}"));
            } else if uploaded_payload(&sent) != block {
                refused.push(format!("{component} {name}: uploaded other bytes"));
            }
            link.lock().await.disconnect();
        }
        assert!(refused.is_empty(), "{refused:#?}");
    }

    /// @test The rails judge each element of an array by the value its
    /// bytes hold, whatever form it comes in, through the real router:
    /// a float32 element sent as the hex of 11.0 or of +inf under max 10,
    /// and a double element sent as the hex of 11.0 or of NaN there, are
    /// refused with 422 naming the field, and nothing reaches the
    /// vehicle, as 11 as a number and the whole field's hex are. Element
    /// hex inside the rails uploads.
    #[tokio::test]
    async fn the_rails_judge_each_array_element_in_any_form() {
        let dict: ComponentDict = serde_json::from_value(json!({
            "component": "Elements",
            "structs": { "ElementsParams": { "category": "TUNABLE_PARAM", "size": 16, "fields": [
                { "name": "fl", "type": "array", "offset": 0, "size": 8,
                  "element_type": "float", "dims": [2], "constraints": { "max": 10 } },
                { "name": "dl", "type": "array", "offset": 8, "size": 8,
                  "element_type": "double", "dims": [1], "constraints": { "max": 10 } },
            ]}},
        }))
        .unwrap();
        let dicts = StructDictionary {
            components: HashMap::from([("Elements".to_string(), dict)]),
        };
        let mut block = 1.0f32.to_le_bytes().to_vec();
        block.extend(2.0f32.to_le_bytes());
        block.extend(3.0f64.to_le_bytes());
        let raw_hex = hex::encode(&block);
        let (vehicle, sent) = fake_vehicle(block).await;
        let server = Server::with_dicts(APEX_TARGET, dicts);
        let link = server.link("target-0").await;
        link.lock()
            .await
            .connect(&vehicle.ip().to_string(), vehicle.port())
            .await
            .unwrap();
        let uri = "/api/targets/target-0/params/00D000/update";
        let update = |fields: &str| format!(r#"{{"fields":{{{fields}}},"raw_hex":"{raw_hex}"}}"#);
        let mut wrong = Vec::new();

        for (fields, refusal) in [
            (r#""fl":["00003041",0]"#, "fl: 11 above max 10"),
            (
                r#""fl":[0,"0000807f"]"#,
                "fl: inf is not finite, so outside the rails",
            ),
            (r#""dl":["0000000000002640"]"#, "dl: 11 above max 10"),
            (
                r#""dl":["000000000000f87f"]"#,
                "dl: NaN is not finite, so outside the rails",
            ),
            (r#""fl":[11,0]"#, "fl: 11 above max 10"),
            (r#""fl":"0000304100000000""#, "fl: 11 above max 10"),
        ] {
            sent.lock().unwrap().clear();
            let (status, body) = server.post_text(uri, &update(fields)).await;
            let reached = !sent.lock().unwrap().is_empty();
            let want = format!("Constraint violation(s): {refusal}");
            if (status, body.as_str(), reached)
                != (StatusCode::UNPROCESSABLE_ENTITY, want.as_str(), false)
            {
                wrong.push(format!(
                    "{fields}: {status} {body} (reached the vehicle: {reached})"
                ));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");

        sent.lock().unwrap().clear();
        let inside = r#""fl":["00002041",1],"dl":["0000000000002440"]"#;
        let (status, body) = server.post_text(uri, &update(inside)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let mut want = 10.0f32.to_le_bytes().to_vec();
        want.extend(1.0f32.to_le_bytes());
        want.extend(10.0f64.to_le_bytes());
        assert_eq!(uploaded_payload(&sent), want);
        link.lock().await.disconnect();
    }

    /// @test A float32 applied at its rail applies again unedited, in
    /// either byte order, through the real router: 0.1 under max 0.1 is
    /// accepted and written as the float32 nearest 0.1, the read then
    /// gives that float32 as 0.10000000149011612, and sending the read
    /// back unedited is accepted and writes the same bytes.
    #[tokio::test]
    async fn a_float32_applied_at_its_rail_applies_again_unedited() {
        for (byte_order, big_endian) in [(None, false), (Some("be"), true)] {
            let dicts = || {
                let dict: ComponentDict = serde_json::from_value(json!({
                    "component": "Fine",
                    "byte_order": byte_order,
                    "structs": { "FineParams": { "category": "TUNABLE_PARAM", "size": 4, "fields": [
                        { "name": "f", "type": "float", "offset": 0, "size": 4,
                          "constraints": { "max": 0.1 } },
                    ]}},
                }))
                .unwrap();
                StructDictionary {
                    components: HashMap::from([("Fine".to_string(), dict)]),
                }
            };
            let mut tenth = 0.1f32.to_le_bytes().to_vec();
            if big_endian {
                tenth.reverse();
            }
            let uri = "/api/targets/target-0/params/00D000";

            let (vehicle, sent) = fake_vehicle(vec![0; 4]).await;
            let server = Server::with_dicts(APEX_TARGET, dicts());
            let link = server.link("target-0").await;
            link.lock()
                .await
                .connect(&vehicle.ip().to_string(), vehicle.port())
                .await
                .unwrap();
            let (status, body) = server
                .post_text(
                    &format!("{uri}/update"),
                    r#"{"fields":{"f":0.1},"raw_hex":"00000000"}"#,
                )
                .await;
            assert_eq!(status, StatusCode::OK, "{byte_order:?} apply: {body}");
            let written = uploaded_payload(&sent);
            assert_eq!(written, tenth, "{byte_order:?}");
            link.lock().await.disconnect();

            // The vehicle now holds what was written; read it back and
            // send the read back unedited.
            let (vehicle, sent) = fake_vehicle(written.clone()).await;
            link.lock()
                .await
                .connect(&vehicle.ip().to_string(), vehicle.port())
                .await
                .unwrap();
            let (status, read) = server.get(uri).await;
            assert_eq!(status, StatusCode::OK, "{read}");
            assert!(read.contains(r#""f":0.10000000149011612"#), "{read}");
            sent.lock().unwrap().clear();
            let unedited = format!(
                r#"{{"fields":{},"raw_hex":"{}"}}"#,
                member_text(&read, "fields"),
                hex::encode(&written)
            );
            let (status, body) = server.post_text(&format!("{uri}/update"), &unedited).await;
            assert_eq!(status, StatusCode::OK, "{byte_order:?} re-apply: {body}");
            assert_eq!(uploaded_payload(&sent), written, "{byte_order:?}");
            link.lock().await.disconnect();
        }
    }

    /// @test The staged digest and the staged verify relay what the
    /// vehicle reports: the digest's rows with their hashes and verdict
    /// names, and one component's verdict with the hashes its staged
    /// file declares. The verify sends the component's uid. A reply too
    /// short to parse is a 502, as is a link that is down.
    #[tokio::test]
    async fn the_staged_digest_and_verify_relay_the_vehicles_verdicts() {
        let mut page = Vec::new();
        page.extend(2u16.to_le_bytes()); // total
        page.extend(0u16.to_le_bytes()); // first
        page.extend([2, 0, 0, 0]); // count, reserved
        for (uid, hash, crc, verdict) in [
            (0x00D000u32, 0xAABBCCDDu32, 0x11223344u32, 0u8),
            (0x00D001, 0, 0, 7),
        ] {
            page.extend(uid.to_le_bytes());
            page.extend(hash.to_le_bytes());
            page.extend(crc.to_le_bytes());
            page.extend([verdict, 0, 0, 0]);
        }
        let mut verdict = vec![9u8, 0, 0, 0];
        verdict.extend(0xFEF9BC60u32.to_le_bytes());
        verdict.extend(0x600DF00Du32.to_le_bytes());
        let digest = "/api/targets/target-0/tprm/staged";
        let verify = || {
            request(
                Method::POST,
                "/api/targets/target-0/params/00D000/verify",
                &[],
                None,
            )
        };

        let (vehicle, sent) = vehicle_answering(vec![
            (tprm::OP_READBACK_TPRM, page),
            (tprm::OP_VERIFY_TPRM, verdict),
        ])
        .await;
        let server = server_for(vehicle);
        let (status, body) = server.get(digest).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
        let (status, body) = server.call(verify()).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");

        let link = server.link("target-0").await;
        link.lock()
            .await
            .connect(&vehicle.ip().to_string(), vehicle.port())
            .await
            .unwrap();
        let (status, body) = server.get(digest).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            parsed(&body),
            json!({ "total": 2, "first": 0, "rows": [
                {
                    "fullUid": "0x00D000", "layout_hash": "0xAABBCCDD",
                    "payload_crc": "0x11223344", "verdict": 0, "verdict_name": "OK"
                },
                {
                    "fullUid": "0x00D001", "layout_hash": "0x00000000",
                    "payload_crc": "0x00000000", "verdict": 7, "verdict_name": "CRC_MISMATCH"
                }
            ] })
        );
        let (status, body) = server.call(verify()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            parsed(&body),
            json!({
                "fullUid": "0x00D000",
                "ok": false,
                "verdict": 9,
                "verdict_name": "CONSTRAINT_VIOLATION",
                "declared_layout_hash": "0xFEF9BC60",
                "declared_payload_crc": "0x600DF00D"
            })
        );
        assert_eq!(
            *sent.lock().unwrap(),
            [
                (tprm::OP_READBACK_TPRM, vec![]),
                (tprm::OP_VERIFY_TPRM, 0x00D000u32.to_le_bytes().to_vec())
            ]
        );
        link.lock().await.disconnect();

        // A vehicle whose replies carry nothing to parse.
        let (vehicle, _sent) = vehicle_answering(vec![]).await;
        let server = server_for(vehicle);
        let link = server.link("target-0").await;
        link.lock()
            .await
            .connect(&vehicle.ip().to_string(), vehicle.port())
            .await
            .unwrap();
        let (status, body) = server.get(digest).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
        assert!(body.contains("digest parse"), "{body}");
        let (status, body) = server.call(verify()).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
        assert!(body.contains("verdict parse"), "{body}");
        link.lock().await.disconnect();
    }
}
