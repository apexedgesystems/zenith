//! Signing in: the bearer login, socket tickets and browser sessions.

use std::net::SocketAddr;

use axum::extract::{ConnectInfo, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use axum::Extension;
use serde::Deserialize;

use crate::core::session::{EndReason, Session, SessionStatus};
use crate::storage::telemetry_db::DbError;
use crate::{now_ms, record_audit, Actor, AppState};

#[derive(Deserialize)]
pub(crate) struct LoginRequest {
    username: String,
    password: String,
}

/// The bearer-token login. Both outcomes are audited as signing in at
/// the session door is, marked as this login; the password never is.
pub(crate) async fn login(
    State(state): State<AppState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Json(body): Json<LoginRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let st = state.read().await;

    if !st.config.auth.enabled {
        return Ok(Json(serde_json::json!({
            "token": "auth-disabled",
            "message": "Authentication is disabled",
        })));
    }

    // Credential check: the argon2 hash from config is the gate; the
    // signing secret is never compared against user input. Boot
    // validation guarantees password_hash is present when auth is on.
    let auth = st.config.auth.clone();
    let db = st.db.clone();
    drop(st);

    let ok = crate::core::auth::verify_credentials(
        &body.username,
        &body.password,
        &auth.username,
        &auth.password_hash,
    );
    let ip = addr.ip().to_string();
    const DETAIL: Option<&str> = Some("bearer token");

    if !ok {
        let actor = crate::core::auth::refused_sign_in_actor(&body.username, &auth.username);
        record_audit(
            &db,
            actor,
            "sign_in",
            None,
            DETAIL,
            "err: invalid credentials",
            Some(&ip),
        );
        return Err((StatusCode::UNAUTHORIZED, "Invalid credentials".to_string()));
    }
    let token =
        crate::core::auth::mint_token(&body.username, &auth.secret, chrono::Utc::now().timestamp());
    let outcome = match &token {
        Ok(_) => "ok".to_string(),
        Err(e) => format!("err: {}", e),
    };
    record_audit(
        &db,
        &body.username,
        "sign_in",
        None,
        DETAIL,
        &outcome,
        Some(&ip),
    );
    let token = token.map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("JWT error: {}", e),
        )
    })?;

    Ok(Json(serde_json::json!({
        "token": token,
        "expires_in": crate::core::auth::TOKEN_TTL_SECS,
    })))
}

/// Mint a short-lived single-purpose WebSocket ticket for the caller.
/// Browsers cannot set Authorization on WebSocket upgrades, so a client
/// holding a bearer token trades it for a 30 s ticket and puts THAT on
/// the query string -- a leaked ticket is stale before a log file is
/// ever read. A signed-in browser opens the socket with its session
/// cookie instead and is refused a ticket: a ticket socket is tied to
/// no session, so it would outlive the session that minted it.
pub(crate) async fn ws_ticket(
    State(state): State<AppState>,
    axum::Extension(actor): axum::Extension<Actor>,
    session: Option<Extension<Session>>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let (enabled, secret) = {
        let st = state.read().await;
        (st.config.auth.enabled, st.config.auth.secret.clone())
    };
    if !enabled {
        return Ok(Json(serde_json::json!({ "ticket": "auth-disabled" })));
    }
    if session.is_some() {
        return Err((
            StatusCode::FORBIDDEN,
            "tickets are for bearer-token clients; a signed-in browser opens the \
             telemetry socket with its session"
                .to_string(),
        ));
    }
    let ticket =
        crate::core::auth::mint_ws_ticket(&actor.0, &secret, chrono::Utc::now().timestamp())
            .map_err(|e| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("JWT error: {}", e),
                )
            })?;
    Ok(Json(serde_json::json!({
        "ticket": ticket,
        "expires_in": crate::core::auth::WS_TICKET_TTL_SECS,
    })))
}

#[derive(Deserialize)]
pub(crate) struct SignInRequest {
    username: String,
    password: String,
}

/// The caller's browser session: user, both deadlines and the server
/// clock. 401 without a live session (bearer and ticket callers have
/// none); `{"auth_enabled": false}` when auth is off.
pub(crate) async fn session_status(
    State(state): State<AppState>,
    session: Option<Extension<Session>>,
) -> Result<Json<SessionStatus>, (StatusCode, String)> {
    if !state.read().await.config.auth.enabled {
        return Ok(Json(SessionStatus::disabled()));
    }
    let Some(Extension(s)) = session else {
        return Err((
            StatusCode::UNAUTHORIZED,
            "no browser session (bearer and ticket credentials carry none)".to_string(),
        ));
    };
    Ok(Json(SessionStatus::live(&s, now_ms())))
}

/// Sign in: the configured credential check, then a new session whose
/// id goes into the cookie and nowhere else. Both outcomes are
/// audited; the password never is.
pub(crate) async fn session_sign_in(
    State(state): State<AppState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Json(body): Json<SignInRequest>,
) -> Result<Response, (StatusCode, String)> {
    let (auth, sessions, db) = {
        let st = state.read().await;
        (st.config.auth.clone(), st.sessions.clone(), st.db.clone())
    };
    if !auth.enabled {
        return Ok(Json(SessionStatus::disabled()).into_response());
    }
    let ip = addr.ip().to_string();
    let cookie_secure = auth.cookie_secure;
    // argon2 verification and the row insert both block; neither runs
    // on a runtime worker.
    let created = tokio::task::spawn_blocking(move || {
        let ok = crate::core::auth::verify_credentials(
            &body.username,
            &body.password,
            &auth.username,
            &auth.password_hash,
        );
        if !ok {
            let actor = crate::core::auth::refused_sign_in_actor(&body.username, &auth.username);
            record_audit(
                &db,
                actor,
                "sign_in",
                None,
                None,
                "err: invalid credentials",
                Some(&ip),
            );
            return Ok(None);
        }
        let now = now_ms();
        let status = match sessions.create(&body.username, now) {
            Ok((id, session)) => Ok(Some((id, SessionStatus::live(&session, now)))),
            Err(e) => Err(e),
        };
        let outcome = match &status {
            Ok(_) => "ok".to_string(),
            Err(e) => format!("err: {}", e),
        };
        record_audit(
            &db,
            &body.username,
            "sign_in",
            None,
            None,
            &outcome,
            Some(&ip),
        );
        status
    })
    .await
    .map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("sign-in failed: {}", e),
        )
    })?
    .map_err(|e: DbError| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("session not stored: {}", e),
        )
    })?;
    let Some((id, status)) = created else {
        return Err((StatusCode::UNAUTHORIZED, "invalid credentials".to_string()));
    };
    Ok((
        [(
            header::SET_COOKIE,
            crate::core::session::set_cookie(&id, cookie_secure),
        )],
        Json(status),
    )
        .into_response())
}

/// The keep-alive: restarts the idle limit, never past the absolute
/// one. Only this endpoint extends a session; the UI calls it after
/// operator input, never on a timer.
pub(crate) async fn session_refresh(
    State(state): State<AppState>,
    session: Option<Extension<Session>>,
) -> Result<Json<SessionStatus>, (StatusCode, String)> {
    let (enabled, sessions) = {
        let st = state.read().await;
        (st.config.auth.enabled, st.sessions.clone())
    };
    if !enabled {
        return Ok(Json(SessionStatus::disabled()));
    }
    let Some(Extension(s)) = session else {
        return Err((
            StatusCode::UNAUTHORIZED,
            "no browser session to keep alive".to_string(),
        ));
    };
    let now = now_ms();
    let refreshed = tokio::task::spawn_blocking(move || sessions.refresh(&s.key, now))
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("keep-alive failed: {}", e),
            )
        })?
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("keep-alive not stored: {}", e),
            )
        })?;
    match refreshed {
        Some(s) => Ok(Json(SessionStatus::live(&s, now))),
        None => Err((StatusCode::UNAUTHORIZED, "session ended".to_string())),
    }
}

/// Sign out: end the caller's session (its sockets close) and clear
/// the cookie. 204 whether or not the session was still alive, so a
/// browser holding a dead cookie can still clear it; an end that
/// cannot be recorded is a 500 and leaves the session live.
pub(crate) async fn session_sign_out(
    State(state): State<AppState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    session: Option<Extension<Session>>,
) -> Result<Response, (StatusCode, String)> {
    let (enabled, cookie_secure, sessions, db) = {
        let st = state.read().await;
        (
            st.config.auth.enabled,
            st.config.auth.cookie_secure,
            st.sessions.clone(),
            st.db.clone(),
        )
    };
    if !enabled {
        return Ok(StatusCode::NO_CONTENT.into_response());
    }
    if let Some(Extension(s)) = session {
        let ip = addr.ip().to_string();
        tokio::task::spawn_blocking(move || {
            if let Some(user) = sessions.end(&s.key, EndReason::SignedOut)? {
                record_audit(&db, &user, "sign_out", None, None, "ok", Some(&ip));
            }
            Ok::<(), DbError>(())
        })
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("sign-out failed: {}", e),
            )
        })?
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("sign-out not recorded, the session is still live: {}", e),
            )
        })?;
    }
    Ok((
        StatusCode::NO_CONTENT,
        [(
            header::SET_COOKIE,
            crate::core::session::clear_cookie(cookie_secure),
        )],
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::*;

    use std::time::Duration;

    use axum::http::Method;
    use serde_json::json;

    use crate::build_router;

    /// @test With auth on the bearer login is audited as signing in at
    /// the session door is: a refusal under "(unknown user)" for a name
    /// that is not the configured one, never the name submitted, and a
    /// success under the user, both marked as the bearer login.
    #[tokio::test]
    async fn the_bearer_login_is_audited_like_a_sign_in() {
        let hash = crate::core::auth::hash_password("pass phrase").unwrap();
        let server = Server::new(&format!(
            r#"
            [auth]
            enabled = true
            secret = "{SECRET}"
            username = "ops"
            password_hash = "{hash}"
            {APEX_TARGET}
            "#
        ));
        let login = |user: &str, password: &str| {
            request(
                Method::POST,
                "/api/auth/login",
                &[],
                Some(json!({ "username": user, "password": password })),
            )
        };

        let (status, body) = server.call(login("hunter2", "x")).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        let (status, body) = server.call(login("ops", "pass phrase")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body.contains("\"token\""), "{body}");

        let audited: Vec<(String, String, Option<String>, String)> = server
            .audit()
            .into_iter()
            .map(|e| (e.actor, e.action, e.detail, e.status))
            .collect();
        let bearer = Some("bearer token".to_string());
        assert_eq!(
            audited,
            [
                (
                    "(unknown user)".to_string(),
                    "sign_in".to_string(),
                    bearer.clone(),
                    "err: invalid credentials".to_string()
                ),
                (
                    "ops".to_string(),
                    "sign_in".to_string(),
                    bearer,
                    "ok".to_string()
                ),
            ]
        );
    }

    /// @test With auth on, a bearer-token client is given a socket
    /// ticket, and that ticket opens the telemetry socket through the
    /// router on a real connection: a sample published for the target
    /// arrives as a JSON frame. A signed-in browser is refused a ticket,
    /// since its session opens the socket. With auth off the route
    /// hands back a placeholder.
    #[tokio::test]
    async fn a_ticket_from_the_ticket_route_opens_the_socket_and_samples_arrive() {
        use futures_util::StreamExt;
        let server = Server::new(&auth_on());
        let now = chrono::Utc::now().timestamp();
        let token = crate::core::auth::mint_token("api-client", SECRET, now).unwrap();
        let bearer = format!("Bearer {token}");
        let sessions = server.state.read().await.sessions.clone();
        let (session, _) = sessions.create("ops", now_ms()).unwrap();
        let cookie = format!("{}={session}", crate::core::session::COOKIE_NAME);
        let ask =
            |headers: &[(&str, &str)]| request(Method::POST, "/api/auth/ws-ticket", headers, None);

        let (status, body) = server
            .call(ask(&[
                ("cookie", &cookie),
                ("sec-fetch-site", "same-origin"),
            ]))
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        let (status, body) = server.call(ask(&[("authorization", &bearer)])).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let answer = parsed(&body);
        assert_eq!(
            answer["expires_in"],
            json!(crate::core::auth::WS_TICKET_TTL_SECS)
        );
        let ticket = answer["ticket"].as_str().unwrap().to_string();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = build_router(server.state.clone(), &[], 50);
        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap()
        });
        let live = format!("ws://{addr}/api/targets/target-0/telemetry/live");
        assert!(
            tokio_tungstenite::connect_async(live.as_str())
                .await
                .is_err(),
            "the socket opened with no credential"
        );
        let (mut socket, _) = tokio_tungstenite::connect_async(format!("{live}?ticket={ticket}"))
            .await
            .expect("the ticket did not open the socket");

        let sample_tx = server.state.read().await.targets["target-0"]
            .sample_tx
            .clone();
        sample_tx.send(sample("A.x", 5_000, 1.5)).unwrap();
        let frame = tokio::time::timeout(Duration::from_secs(5), socket.next())
            .await
            .expect("no frame arrived")
            .expect("the socket closed")
            .unwrap();
        let sent = parsed(frame.to_text().unwrap());
        assert_eq!(
            (&sent["channel"], &sent["timestamp_ms"], &sent["value"]),
            (&json!("A.x"), &json!(5_000), &json!(1.5))
        );

        let open = Server::new(APEX_TARGET);
        let (status, body) = open.call(ask(&[])).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(parsed(&body), json!({ "ticket": "auth-disabled" }));
    }

    /// @test The keep-alive route extends the caller's browser session
    /// and reports it live. A bearer-token client has no session to keep
    /// alive and is refused, as is a session that has ended. With auth
    /// off the route says so and keeps nothing.
    #[tokio::test]
    async fn the_keep_alive_route_refreshes_a_browser_session_only() {
        let server = Server::new(&auth_on());
        let now = chrono::Utc::now().timestamp();
        let token = crate::core::auth::mint_token("api-client", SECRET, now).unwrap();
        let bearer = format!("Bearer {token}");
        let sessions = server.state.read().await.sessions.clone();
        let (session, _) = sessions.create("ops", now_ms()).unwrap();
        let cookie = format!("{}={session}", crate::core::session::COOKIE_NAME);
        let refresh = |headers: &[(&str, &str)]| {
            request(Method::POST, "/api/auth/session/refresh", headers, None)
        };
        let as_browser = [
            ("cookie", cookie.as_str()),
            ("sec-fetch-site", "same-origin"),
        ];

        let (status, body) = server.call(refresh(&as_browser)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let live = parsed(&body);
        assert_eq!(
            (&live["auth_enabled"], &live["user"]),
            (&json!(true), &json!("ops")),
            "{body}"
        );

        let (status, body) = server.call(refresh(&[("authorization", &bearer)])).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        assert!(body.contains("no browser session"), "{body}");

        let (status, body) = server
            .call(request(
                Method::DELETE,
                "/api/auth/session",
                &as_browser,
                None,
            ))
            .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
        let (status, body) = server.call(refresh(&as_browser)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");

        let open = Server::new(APEX_TARGET);
        let (status, body) = open.call(refresh(&[])).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(parsed(&body)["auth_enabled"], false, "{body}");
    }
}
