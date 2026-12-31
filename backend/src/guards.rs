//! The two layers in front of every `/api` route: credentials and the
//! per-client rate limit. Both pass everything through when auth is off.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::middleware::Next;
use axum::response::Response;

use crate::core::auth::Credential;
use crate::{now_ms, Actor, AppState};

/// Authenticate the request and record who it is for. Skips everything
/// when auth is disabled in config (the default for development).
///
/// Whitelisted paths bypass auth: `/api/auth/login` (otherwise nobody could
/// log in) and `/api/health` (used by load balancers and the image's
/// health check, `zenith --health-check`).
/// Signing in and out at `/api/auth/session` need no live credential.
pub(crate) async fn auth_middleware(
    State(state): State<AppState>,
    headers: HeaderMap,
    mut request: Request,
    next: Next,
) -> Result<Response, (StatusCode, String)> {
    // Whitelist
    let path = request.uri().path();
    // The middleware is layered on the nested /api router, so the
    // prefix is already stripped from the path it sees.
    if path == "/auth/login" || path == "/health" {
        request
            .extensions_mut()
            .insert(Actor(Arc::from("operator")));
        return Ok(next.run(request).await);
    }
    let session_door =
        path == "/auth/session" && matches!(*request.method(), Method::POST | Method::DELETE);
    let socket = opens_telemetry_socket(path);

    // CRITICAL: read the config under a SHORT-lived guard and then drop
    // it before calling next.run(). Holding the guard across the await
    // would deadlock with any handler that takes a write lock (e.g.
    // connect_target), because tokio's RwLock is writer-preferring.
    let (auth_enabled, secret, sessions) = {
        let st = state.read().await;
        (
            st.config.auth.enabled,
            st.config.auth.secret.clone(),
            st.sessions.clone(),
        )
    };

    if !auth_enabled {
        request
            .extensions_mut()
            .insert(Actor(Arc::from("operator")));
        return Ok(next.run(request).await);
    }

    // The first credential present decides (core::auth::credential):
    // a bearer token from the Authorization header; else -- for
    // WebSocket upgrades from API clients -- a short-lived ticket on
    // the query string, which MUST be a ticket (ws claim, 30 s expiry,
    // minted via POST /api/auth/ws-ticket) so long-lived tokens never
    // land in request logs, and opens the telemetry socket only; else
    // the browser's session cookie, which must come from the console's
    // own origin for anything that is not a plain read. Validation
    // lives in core (lib-testable); the subject becomes the audit actor
    // for the request.
    let query = request.uri().query().map(str::to_owned);
    let user: Option<Arc<str>> = match crate::core::auth::credential(&headers, query.as_deref()) {
        Credential::Bearer(token) => Some(Arc::from(
            crate::core::auth::validate_token(token, &secret, false)
                .map_err(|e| (StatusCode::UNAUTHORIZED, e))?
                .as_str(),
        )),
        Credential::Ticket(_) if !socket => {
            return Err((
                StatusCode::UNAUTHORIZED,
                "a socket ticket opens the telemetry socket only \
                 (the request was not carried out)"
                    .to_string(),
            ));
        }
        Credential::Ticket(ticket) => Some(Arc::from(
            crate::core::auth::validate_token(ticket, &secret, true)
                .map_err(|e| (StatusCode::UNAUTHORIZED, e))?
                .as_str(),
        )),
        Credential::Cookie(id) => {
            if !crate::core::session::same_origin_allows(request.method(), &headers) {
                return Err((
                    StatusCode::FORBIDDEN,
                    "cross-origin request with a session cookie refused \
                     (the request was not carried out)"
                        .to_string(),
                ));
            }
            match sessions.lookup(id, now_ms()) {
                Some(session) => {
                    let user = session.user.clone();
                    request.extensions_mut().insert(session);
                    Some(user)
                }
                None if session_door => None,
                None => {
                    return Err((
                        StatusCode::UNAUTHORIZED,
                        "session ended or unknown: sign in again \
                         (the request was not carried out)"
                            .to_string(),
                    ))
                }
            }
        }
        Credential::None => None,
    };

    match user {
        Some(user) => {
            request.extensions_mut().insert(Actor(user));
            Ok(next.run(request).await)
        }
        None if session_door => Ok(next.run(request).await),
        None => Err((
            StatusCode::UNAUTHORIZED,
            "missing token or session (the request was not carried out)".to_string(),
        )),
    }
}

/// Whether a request opens a target's telemetry socket, the one route
/// a socket ticket authenticates: `/targets/{id}/telemetry/live`, as
/// the middleware sees it under the /api prefix.
pub(crate) fn opens_telemetry_socket(path: &str) -> bool {
    path.strip_prefix("/targets/")
        .and_then(|rest| rest.strip_suffix("/telemetry/live"))
        .is_some_and(|id| !id.is_empty() && !id.contains('/'))
}

/// A per-IP token bucket for every POST under /api while auth is on: a
/// burst of RATE_LIMIT_BURST, refilled at RATE_LIMIT_PER_SEC. Once the
/// map holds 4096 addresses, each check first evicts the buckets idle
/// long enough to be full again, so it outgrows that only while more
/// addresses than that are active at once.
#[derive(Default)]
pub(crate) struct RateLimiter {
    buckets: tokio::sync::Mutex<HashMap<std::net::IpAddr, TokenBucket>>,
}

pub(crate) struct TokenBucket {
    tokens: f64,
    last_refill: std::time::Instant,
}

pub(crate) const RATE_LIMIT_PER_SEC: f64 = 10.0;
pub(crate) const RATE_LIMIT_BURST: f64 = 30.0;

impl RateLimiter {
    /// Try to consume one token. Returns true if allowed, false if rate-limited.
    async fn check(&self, ip: std::net::IpAddr) -> bool {
        let mut buckets = self.buckets.lock().await;
        let now = std::time::Instant::now();
        // Lazy eviction: a bucket idle long enough to be full again
        // carries no state worth keeping. Bounds the map against
        // address churn without a background task.
        if buckets.len() >= 4096 {
            buckets.retain(|_, b| {
                now.duration_since(b.last_refill).as_secs_f64()
                    < RATE_LIMIT_BURST / RATE_LIMIT_PER_SEC
            });
        }
        let bucket = buckets.entry(ip).or_insert_with(|| TokenBucket {
            tokens: RATE_LIMIT_BURST,
            last_refill: now,
        });
        let elapsed = now.duration_since(bucket.last_refill).as_secs_f64();
        bucket.tokens = (bucket.tokens + elapsed * RATE_LIMIT_PER_SEC).min(RATE_LIMIT_BURST);
        bucket.last_refill = now;
        if bucket.tokens >= 1.0 {
            bucket.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

/// Middleware that enforces RateLimiter on POST endpoints under `/api/`.
/// Skipped when auth is disabled (dev mode) so local development isn't
/// hampered by bursty UI testing.
pub(crate) async fn rate_limit_middleware(
    State(state): State<AppState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    request: Request,
    next: Next,
) -> Result<Response, (StatusCode, String)> {
    if request.method() != axum::http::Method::POST {
        return Ok(next.run(request).await);
    }
    // Same fix as auth_middleware: snapshot needed values from state and
    // drop the guard before calling next.run(). Holding it across the
    // await would deadlock with handlers that take a write lock.
    let (enabled, limiter) = {
        let st = state.read().await;
        (st.config.auth.enabled, st.rate_limiter.clone())
    };
    if !enabled {
        return Ok(next.run(request).await);
    }
    if !limiter.check(addr.ip()).await {
        return Err((
            StatusCode::TOO_MANY_REQUESTS,
            format!(
                "rate limited (max {} req/sec per IP)",
                RATE_LIMIT_PER_SEC as u32
            ),
        ));
    }
    Ok(next.run(request).await)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::*;

    use axum::body::Body;
    use serde_json::json;

    /// @test The auth middleware, through the server's router with auth
    /// on. The open routes answer without a credential: health, the
    /// bearer login, and signing in and out at the session door (the
    /// session's status is no door). A protected route refuses no
    /// credential, a malformed bearer token, a bearer token sent as a
    /// query ticket, an unknown session cookie, and a bad bearer token
    /// even beside a live cookie (the first credential present decides).
    /// A bearer token, a session cookie (writing only from the console's
    /// own origin) and a socket ticket on the telemetry socket pass, and
    /// each write is audited under its credential's subject.
    #[tokio::test]
    async fn the_auth_middleware_admits_each_credential_only_where_it_belongs() {
        let server = Server::new(&auth_on());
        let now = chrono::Utc::now().timestamp();
        let token = crate::core::auth::mint_token("api-client", SECRET, now).unwrap();
        let bearer = format!("Bearer {token}");
        let ticket = crate::core::auth::mint_ws_ticket("api-client", SECRET, now).unwrap();
        let sessions = server.state.read().await.sessions.clone();
        let (id, _) = sessions.create("ops", now_ms()).unwrap();
        let cookie = format!("{}={id}", crate::core::session::COOKIE_NAME);
        let upgrade = [
            ("connection", "upgrade"),
            ("upgrade", "websocket"),
            ("sec-websocket-version", "13"),
            ("sec-websocket-key", "AAAAAAAAAAAAAAAAAAAAAA=="),
        ];
        let socket =
            |credential: &str| format!("/api/targets/target-0/telemetry/live?ticket={credential}");
        let nobody = || Some(json!({ "username": "nobody", "password": "x" }));
        let disconnect = "/api/targets/target-0/disconnect";
        let (get, post) = (Method::GET, Method::POST);

        type Row = (
            &'static str,
            axum::http::Request<Body>,
            StatusCode,
            &'static str,
        );
        let rows: Vec<Row> = vec![
            (
                "health is open",
                request(get.clone(), "/api/health", &[], None),
                StatusCode::OK,
                "\"status\"",
            ),
            (
                "the bearer login is open",
                request(post.clone(), "/api/auth/login", &[], nobody()),
                StatusCode::UNAUTHORIZED,
                "Invalid credentials",
            ),
            (
                "signing in needs no session",
                request(post.clone(), "/api/auth/session", &[], nobody()),
                StatusCode::UNAUTHORIZED,
                "invalid credentials",
            ),
            (
                "signing out needs no session",
                request(Method::DELETE, "/api/auth/session", &[], None),
                StatusCode::NO_CONTENT,
                "",
            ),
            (
                "the session's status is no door",
                request(get.clone(), "/api/auth/session", &[], None),
                StatusCode::UNAUTHORIZED,
                "missing token or session",
            ),
            (
                "no credential",
                request(get.clone(), "/api/targets", &[], None),
                StatusCode::UNAUTHORIZED,
                "missing token or session",
            ),
            (
                "a malformed bearer token",
                request(
                    get.clone(),
                    "/api/targets",
                    &[("authorization", "Bearer not-a-token")],
                    None,
                ),
                StatusCode::UNAUTHORIZED,
                "invalid token",
            ),
            (
                "a bearer token as a query ticket",
                request(get.clone(), &socket(&token), &upgrade, None),
                StatusCode::UNAUTHORIZED,
                "query credentials must be ws tickets",
            ),
            (
                "an unknown session cookie",
                request(
                    get.clone(),
                    "/api/targets",
                    &[("cookie", "zenith_session=unknown")],
                    None,
                ),
                StatusCode::UNAUTHORIZED,
                "session ended or unknown",
            ),
            (
                "a bad bearer token beside a live cookie",
                request(
                    get.clone(),
                    "/api/targets",
                    &[("authorization", "Bearer not-a-token"), ("cookie", &cookie)],
                    None,
                ),
                StatusCode::UNAUTHORIZED,
                "invalid token",
            ),
            (
                "a bearer token",
                request(
                    get.clone(),
                    "/api/targets",
                    &[("authorization", &bearer)],
                    None,
                ),
                StatusCode::OK,
                "\"targets\"",
            ),
            (
                "a session cookie",
                request(get.clone(), "/api/targets", &[("cookie", &cookie)], None),
                StatusCode::OK,
                "\"targets\"",
            ),
            (
                "a session write from another site",
                request(
                    post.clone(),
                    disconnect,
                    &[("cookie", &cookie), ("sec-fetch-site", "cross-site")],
                    None,
                ),
                StatusCode::FORBIDDEN,
                "cross-origin request with a session cookie refused",
            ),
            (
                "a session write from the console",
                request(
                    post.clone(),
                    disconnect,
                    &[("cookie", &cookie), ("sec-fetch-site", "same-origin")],
                    None,
                ),
                StatusCode::OK,
                "disconnected",
            ),
            (
                "a bearer write",
                request(
                    post.clone(),
                    disconnect,
                    &[("authorization", &bearer)],
                    None,
                ),
                StatusCode::OK,
                "disconnected",
            ),
            (
                "a ticket on the telemetry socket",
                request(get.clone(), &socket(&ticket), &upgrade, None),
                StatusCode::UPGRADE_REQUIRED,
                "",
            ),
        ];
        for (label, request, status, fragment) in rows {
            let (got, body) = server.call(request).await;
            assert_eq!(got, status, "{label}: {body}");
            assert!(body.contains(fragment), "{label}: {body}");
        }

        let audited: Vec<(String, String, String)> = server
            .audit()
            .into_iter()
            .map(|e| (e.actor, e.action, e.status))
            .collect();
        let expected = [
            ("(unknown user)", "sign_in", "err: invalid credentials"),
            ("(unknown user)", "sign_in", "err: invalid credentials"),
            ("ops", "disconnect_target", "ok"),
            ("api-client", "disconnect_target", "ok"),
        ]
        .map(|(actor, action, status)| (actor.into(), action.into(), status.into()));
        assert_eq!(audited, expected);
    }

    /// @test With auth off the middleware passes every request as the
    /// anonymous operator: no credential is asked for, and a write is
    /// audited under "operator".
    #[tokio::test]
    async fn with_auth_off_every_request_is_the_operator() {
        let server = Server::new(APEX_TARGET);
        let (status, body) = server
            .call(request(
                Method::POST,
                "/api/targets/target-0/disconnect",
                &[],
                None,
            ))
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let audit = server.audit();
        assert_eq!(audit.len(), 1);
        assert_eq!(audit[0].actor, "operator");
    }

    /// @test A socket ticket opens the telemetry socket and nothing else:
    /// on another route's query string, for a read or a write, or in any
    /// route's Authorization header, it is refused, and nothing is done;
    /// on the socket's query string it passes.
    #[tokio::test]
    async fn a_socket_ticket_opens_only_the_telemetry_socket() {
        let server = Server::new(&auth_on());
        let now = chrono::Utc::now().timestamp();
        let ticket = crate::core::auth::mint_ws_ticket("api-client", SECRET, now).unwrap();
        let as_bearer = format!("Bearer {ticket}");
        let upgrade = [
            ("connection", "upgrade"),
            ("upgrade", "websocket"),
            ("sec-websocket-version", "13"),
            ("sec-websocket-key", "AAAAAAAAAAAAAAAAAAAAAA=="),
        ];
        let mut upgrade_as_bearer = upgrade.to_vec();
        upgrade_as_bearer.push(("authorization", as_bearer.as_str()));
        let socket = format!("/api/targets/target-0/telemetry/live?ticket={ticket}");

        for (label, request) in [
            (
                "a read",
                request(
                    Method::GET,
                    &format!("/api/targets?ticket={ticket}"),
                    &[],
                    None,
                ),
            ),
            (
                "a write",
                request(
                    Method::POST,
                    &format!("/api/targets/target-0/disconnect?ticket={ticket}"),
                    &[],
                    None,
                ),
            ),
            (
                "a header",
                request(
                    Method::GET,
                    "/api/targets",
                    &[("authorization", &as_bearer)],
                    None,
                ),
            ),
            (
                "a header on the socket",
                request(
                    Method::GET,
                    "/api/targets/target-0/telemetry/live",
                    &upgrade_as_bearer,
                    None,
                ),
            ),
        ] {
            let (status, body) = server.call(request).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{label}: {body}");
        }
        assert!(
            server.audit().is_empty(),
            "a refused ticket's write was carried out"
        );

        let (status, body) = server
            .call(request(Method::GET, &socket, &upgrade, None))
            .await;
        assert_eq!(status, StatusCode::UPGRADE_REQUIRED, "{body}");
    }
}
