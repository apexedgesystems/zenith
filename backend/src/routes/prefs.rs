//! Operator preferences, keyed by scope, kind and name.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::Json;

use crate::AppState;

/// Guard a preference key triple. Scope is "global" or a live
/// "target:<id>"; kind and name are short slug identifiers. Bounded
/// so junk scopes cannot pile rows into the shared database file.
pub(crate) async fn validate_pref_key(
    state: &AppState,
    scope: &str,
    kind: &str,
    name: &str,
) -> Result<(), (StatusCode, String)> {
    let slug_ok = |s: &str| {
        !s.is_empty()
            && s.len() <= 64
            && s.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
    };
    if !slug_ok(kind) || !slug_ok(name) {
        return Err((
            StatusCode::BAD_REQUEST,
            "kind and name must be short lowercase slugs".to_string(),
        ));
    }
    if scope == "global" {
        return Ok(());
    }
    if let Some(id) = scope.strip_prefix("target:") {
        let st = state.read().await;
        if st.targets.contains_key(id) {
            return Ok(());
        }
        return Err((StatusCode::NOT_FOUND, format!("Target '{}' not found", id)));
    }
    Err((
        StatusCode::BAD_REQUEST,
        "scope must be 'global' or 'target:<id>'".to_string(),
    ))
}

pub(crate) async fn list_prefs(
    State(state): State<AppState>,
    Path((scope, kind)): Path<(String, String)>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    validate_pref_key(&state, &scope, &kind, "x").await?;
    let db = { state.read().await.db.clone() };
    let rows = db
        .list_prefs(&scope, &kind)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("{}", e)))?;
    let mut prefs = serde_json::Map::new();
    for (name, value) in rows {
        prefs.insert(
            name,
            serde_json::from_str(&value).unwrap_or(serde_json::Value::Null),
        );
    }
    Ok(Json(serde_json::json!({ "prefs": prefs })))
}

pub(crate) async fn get_pref_value(
    State(state): State<AppState>,
    Path((scope, kind, name)): Path<(String, String, String)>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    validate_pref_key(&state, &scope, &kind, &name).await?;
    let db = { state.read().await.db.clone() };
    match db
        .get_pref(&scope, &kind, &name)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("{}", e)))?
    {
        Some(text) => Ok(Json(
            serde_json::from_str(&text).unwrap_or(serde_json::Value::Null),
        )),
        None => Err((StatusCode::NOT_FOUND, "no such preference".to_string())),
    }
}

pub(crate) async fn put_pref(
    State(state): State<AppState>,
    Path((scope, kind, name)): Path<(String, String, String)>,
    Json(value): Json<serde_json::Value>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    validate_pref_key(&state, &scope, &kind, &name).await?;
    let text = serde_json::to_string(&value).unwrap_or_default();
    if text.len() > 32 * 1024 {
        return Err((
            StatusCode::PAYLOAD_TOO_LARGE,
            "preference value exceeds 32KB".to_string(),
        ));
    }
    let db = { state.read().await.db.clone() };
    db.set_pref(&scope, &kind, &name, &text)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("{}", e)))?;
    Ok(Json(serde_json::json!({ "saved": true })))
}

pub(crate) async fn delete_pref(
    State(state): State<AppState>,
    Path((scope, kind, name)): Path<(String, String, String)>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    validate_pref_key(&state, &scope, &kind, &name).await?;
    let db = { state.read().await.db.clone() };
    let existed = db
        .delete_pref(&scope, &kind, &name)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("{}", e)))?;
    Ok(Json(serde_json::json!({ "deleted": existed })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::*;

    use axum::http::Method;
    use serde_json::json;

    /// @test A preference is stored under its scope, kind and name, read
    /// back as the JSON it was given, listed with its kind's others in
    /// that scope only, and deleted once. A scope that is neither
    /// "global" nor a live target, a kind or name that is not a lowercase
    /// slug, and a value past 32 KB are refused and store nothing.
    #[tokio::test]
    async fn preferences_are_kept_listed_and_deleted_by_scope_kind_and_name() {
        let server = Server::new(APEX_TARGET);
        let put = |uri: &str, value: serde_json::Value| request(Method::PUT, uri, &[], Some(value));
        let delete = |uri: &str| request(Method::DELETE, uri, &[], None);

        for (uri, value) in [
            (
                "/api/prefs/global/dashboard/cards",
                json!({ "order": ["a", "b"] }),
            ),
            ("/api/prefs/global/dashboard/summary", json!([1, 2])),
            (
                "/api/prefs/target:target-0/dashboard/cards",
                json!("per target"),
            ),
        ] {
            let (status, body) = server.call(put(uri, value)).await;
            assert_eq!(status, StatusCode::OK, "{uri}: {body}");
            assert_eq!(parsed(&body), json!({ "saved": true }), "{uri}");
        }

        let (status, body) = server.get("/api/prefs/global/dashboard").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            parsed(&body),
            json!({ "prefs": { "cards": { "order": ["a", "b"] }, "summary": [1, 2] } })
        );
        let (status, body) = server.get("/api/prefs/target:target-0/dashboard").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(parsed(&body), json!({ "prefs": { "cards": "per target" } }));
        let (status, body) = server.get("/api/prefs/global/dashboard/cards").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(parsed(&body), json!({ "order": ["a", "b"] }));

        for existed in [true, false] {
            let (status, body) = server
                .call(delete("/api/prefs/global/dashboard/cards"))
                .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(parsed(&body), json!({ "deleted": existed }));
        }
        let (status, body) = server.get("/api/prefs/global/dashboard/cards").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

        for (label, uri, value, refusal) in [
            (
                "a target that does not exist",
                "/api/prefs/target:target-9/dashboard/cards",
                json!(1),
                StatusCode::NOT_FOUND,
            ),
            (
                "a scope of neither form",
                "/api/prefs/everyone/dashboard/cards",
                json!(1),
                StatusCode::BAD_REQUEST,
            ),
            (
                "a kind that is not a slug",
                "/api/prefs/global/Dashboard/cards",
                json!(1),
                StatusCode::BAD_REQUEST,
            ),
            (
                "a name that is not a slug",
                "/api/prefs/global/dashboard/my.cards",
                json!(1),
                StatusCode::BAD_REQUEST,
            ),
            (
                "a value past 32 KB",
                "/api/prefs/global/dashboard/big",
                json!("x".repeat(32 * 1024)),
                StatusCode::PAYLOAD_TOO_LARGE,
            ),
        ] {
            let (status, body) = server.call(put(uri, value)).await;
            assert_eq!(status, refusal, "{label}: {body}");
        }
        let (status, body) = server.get("/api/prefs/global/Dashboard").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        let (_, body) = server.get("/api/prefs/global/dashboard").await;
        assert_eq!(
            parsed(&body),
            json!({ "prefs": { "summary": [1, 2] } }),
            "a refused write stored something"
        );
    }
}
