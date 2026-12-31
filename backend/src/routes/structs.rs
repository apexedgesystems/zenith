//! Struct dictionaries, server-wide and per target.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::Json;

use crate::AppState;

pub(crate) async fn get_structs(State(state): State<AppState>) -> Json<serde_json::Value> {
    let st = state.read().await;
    let dicts = &st.struct_dicts;
    let components: Vec<serde_json::Value> = dicts
        .components
        .values()
        .map(|d| {
            let structs: Vec<serde_json::Value> = d
                .structs
                .iter()
                .map(|(name, sdef)| {
                    serde_json::json!({
                        "name": name,
                        "category": sdef.category,
                        "size": sdef.size,
                        "opcode": sdef.opcode,
                        "fieldCount": sdef.fields.len(),
                    })
                })
                .collect();
            serde_json::json!({
                "component": d.component,
                "structs": structs,
            })
        })
        .collect();
    Json(serde_json::json!({ "components": components }))
}

pub(crate) async fn get_struct_detail(
    State(state): State<AppState>,
    Path(component): Path<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let st = state.read().await;
    let dict = st.struct_dicts.get_component(&component).ok_or((
        StatusCode::NOT_FOUND,
        format!("Component '{}' not found in struct dictionaries", component),
    ))?;
    Ok(Json(serde_json::to_value(dict).unwrap_or_default()))
}

/// Per-target struct dict listing. The global `/api/structs` reads from
/// `st.struct_dicts`, which is the optional fallback dict (often empty).
/// Real struct dicts live per-target so the INSPECT browser, the Dashboard
/// health card path, and anything else that wants typed decoding has to
/// hit these endpoints instead. Falls back to the global dict if the
/// per-target dict is empty.
pub(crate) async fn target_get_structs(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let st = state.read().await;
    let target = st
        .targets
        .get(&id)
        .ok_or((StatusCode::NOT_FOUND, format!("Target '{}' not found", id)))?;
    let dicts = if !target.struct_dicts.components.is_empty() {
        &target.struct_dicts
    } else {
        &st.struct_dicts
    };
    let components: Vec<serde_json::Value> = dicts
        .components
        .values()
        .map(|d| {
            let structs: Vec<serde_json::Value> = d
                .structs
                .iter()
                .map(|(name, sdef)| {
                    serde_json::json!({
                        "name": name,
                        "category": sdef.category,
                        "size": sdef.size,
                        "opcode": sdef.opcode,
                        "fieldCount": sdef.fields.len(),
                    })
                })
                .collect();
            serde_json::json!({
                "component": d.component,
                "structs": structs,
            })
        })
        .collect();
    Ok(Json(serde_json::json!({ "components": components })))
}

pub(crate) async fn target_get_struct_detail(
    State(state): State<AppState>,
    Path((id, component)): Path<(String, String)>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let st = state.read().await;
    let target = st
        .targets
        .get(&id)
        .ok_or((StatusCode::NOT_FOUND, format!("Target '{}' not found", id)))?;
    // Try per-target first, then fall back to global
    let dict = target
        .struct_dicts
        .get_component(&component)
        .or_else(|| st.struct_dicts.get_component(&component))
        .ok_or((
            StatusCode::NOT_FOUND,
            format!(
                "Component '{}' not found in struct dictionaries for target '{}'",
                component, id
            ),
        ))?;
    Ok(Json(serde_json::to_value(dict).unwrap_or_default()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::*;

    use std::sync::Arc;

    use serde_json::json;

    use crate::core::config_manager::StructDictionary;

    /// @test A target's tunable components, struct dictionaries and
    /// command catalog are served as loaded: the tunable listing names
    /// each TUNABLE_PARAM struct with fields, the struct routes list a
    /// component and give its dictionary whole, and the catalog is empty
    /// until one is loaded. A target with no dictionaries of its own
    /// answers from the server-wide ones, which the two untargeted
    /// routes serve. An unknown component or target answers 404.
    #[tokio::test]
    async fn a_targets_dictionaries_and_catalog_are_served_as_loaded() {
        let server = Server::with_dicts(TWO_TARGETS, tunable_dicts());
        let gain = serde_json::to_value(&tunable_dicts().components["Gain"]).unwrap();
        let listing = json!({ "components": [{
            "component": "Gain",
            "structs": [{
                "name": "GainParams",
                "category": "TUNABLE_PARAM",
                "size": 4,
                "opcode": gain["structs"]["GainParams"]["opcode"],
                "fieldCount": 3
            }]
        }] });

        let (status, body) = server.get("/api/targets/target-0/params").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            parsed(&body),
            json!({ "tunable_components": [{
                "component": "Gain", "struct_name": "GainParams", "size": 4, "field_count": 3
            }] })
        );
        let (status, body) = server.get("/api/targets/target-0/structs").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(parsed(&body), listing);
        let (status, body) = server.get("/api/targets/target-0/structs/Gain").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(parsed(&body), gain);

        // Nothing server-wide yet.
        let (status, body) = server.get("/api/structs").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(parsed(&body), json!({ "components": [] }));
        let (status, body) = server.get("/api/structs/Gain").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

        // Server-wide dictionaries, and a target with none of its own.
        {
            let mut st = server.state.write().await;
            st.struct_dicts = Arc::new(tunable_dicts());
            st.targets.get_mut("target-1").unwrap().struct_dicts =
                Arc::new(StructDictionary::default());
        }
        let (_, body) = server.get("/api/structs").await;
        assert_eq!(parsed(&body), listing);
        let (status, body) = server.get("/api/structs/Gain").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(parsed(&body), gain);
        let (_, body) = server.get("/api/targets/target-1/structs").await;
        assert_eq!(parsed(&body), listing, "no fallback to the server-wide set");
        let (status, body) = server.get("/api/targets/target-1/structs/Gain").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(parsed(&body), gain);

        let (status, body) = server.get("/api/targets/target-0/commands").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            parsed(&body),
            json!({ "quickCommands": [], "components": {} })
        );
        let catalog: crate::core::config_manager::CommandConfig = serde_json::from_value(json!({
            "components": { "Motor": {
                "fullUid": "0x00D000",
                "commands": [{ "name": "SET_SPEED", "opcode": "0x0100" }]
            }}
        }))
        .unwrap();
        let expected = serde_json::to_value(&catalog.components).unwrap();
        server
            .state
            .write()
            .await
            .targets
            .get_mut("target-0")
            .unwrap()
            .commands_config = Some(Arc::new(catalog));
        let (_, body) = server.get("/api/targets/target-0/commands").await;
        let served = parsed(&body);
        assert_eq!(served["components"], expected);
        assert_eq!(
            served["components"]["Motor"]["commands"][0]["name"],
            "SET_SPEED"
        );

        for uri in [
            "/api/targets/target-0/structs/Nope",
            "/api/targets/target-9/structs",
            "/api/targets/target-9/structs/Gain",
            "/api/targets/target-9/params",
            "/api/targets/target-9/commands",
        ] {
            let (status, body) = server.get(uri).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{uri}: {body}");
        }
    }
}
