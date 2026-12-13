//! Login and session check.
//!
//! A request is accepted with any of: `Authorization: Bearer <token>`,
//! the `sm_token` cookie, `?token=<token>` (for <img>, WebSocket and
//! clients that want to avoid a CORS preflight), or HTTP Basic with the
//! configured user and password. An empty `web_password` turns the check
//! off.

use crate::state::{bad, fail, reply, AppState, Js};
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;
use base64::Engine;
use parking_lot::Mutex;
use serde::Deserialize;
use serde_json::json;
use std::collections::HashMap;
use std::time::{Duration, Instant};

const SESSION_TTL: Duration = Duration::from_secs(30 * 24 * 3600);
const COOKIE: &str = "sm_token";

#[derive(Default)]
pub struct Sessions {
    tokens: Mutex<HashMap<String, Instant>>,
}

impl Sessions {
    fn create(&self) -> String {
        let mut raw = [0u8; 32];
        getrandom::fill(&mut raw).expect("OS random source");
        let token = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw);
        let mut t = self.tokens.lock();
        let now = Instant::now();
        t.retain(|_, born| now.duration_since(*born) < SESSION_TTL);
        t.insert(token.clone(), now);
        token
    }
    fn valid(&self, token: &str) -> bool {
        match self.tokens.lock().get(token) {
            Some(born) => born.elapsed() < SESSION_TTL,
            None => false,
        }
    }
    fn remove(&self, token: &str) {
        self.tokens.lock().remove(token);
    }
    pub(crate) fn clear(&self) {
        self.tokens.lock().clear();
    }
}

/// Comparison that does not stop at the first different byte.
fn same(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let mut diff = a.len() ^ b.len();
    for i in 0..a.len().max(b.len()) {
        diff |= (*a.get(i).unwrap_or(&0) ^ *b.get(i).unwrap_or(&0)) as usize;
    }
    diff == 0
}

fn cookie_token(headers: &HeaderMap) -> Option<String> {
    for v in headers.get_all(header::COOKIE) {
        for part in v.to_str().ok()?.split(';') {
            if let Some((k, val)) = part.trim().split_once('=') {
                if k == COOKIE && !val.is_empty() {
                    return Some(val.to_string());
                }
            }
        }
    }
    None
}

fn bearer_token(headers: &HeaderMap) -> Option<String> {
    let v = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    v.strip_prefix("Bearer ").map(|s| s.trim().to_string())
}

fn query_token(query: Option<&str>) -> Option<String> {
    query?.split('&').find_map(|kv| kv.strip_prefix("token=")).filter(|t| !t.is_empty()).map(str::to_string)
}

fn basic_ok(state: &AppState, headers: &HeaderMap) -> bool {
    let Some(v) = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()) else { return false };
    let Some(b64) = v.strip_prefix("Basic ") else { return false };
    let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(b64.trim()) else { return false };
    let Ok(text) = String::from_utf8(raw) else { return false };
    let Some((user, pass)) = text.split_once(':') else { return false };
    let cfg = state.ctl.config();
    same(user, &cfg.web_username) & same(pass, &cfg.web_password)
}

pub(crate) fn authorized(state: &AppState, headers: &HeaderMap, query: Option<&str>) -> bool {
    let s = &state.sessions;
    if bearer_token(headers).is_some_and(|t| s.valid(&t))
        || cookie_token(headers).is_some_and(|t| s.valid(&t))
        || query_token(query).is_some_and(|t| s.valid(&t))
    {
        return true;
    }
    if basic_ok(state, headers) {
        return true;
    }
    state.ctl.config().web_password.is_empty()
}

pub async fn require(State(state): State<AppState>, req: Request<Body>, next: Next) -> Response {
    if authorized(&state, req.headers(), req.uri().query()) {
        next.run(req).await
    } else {
        fail(StatusCode::UNAUTHORIZED, "Authentication required")
    }
}

#[derive(Deserialize)]
pub struct LoginBody {
    #[serde(default)]
    username: String,
    #[serde(default)]
    password: String,
}

fn cookie(token: &str, max_age: u64) -> String {
    format!("{COOKIE}={token}; Path=/; HttpOnly; SameSite=Strict; Max-Age={max_age}")
}

pub async fn login(State(state): State<AppState>, body: Option<Js<LoginBody>>) -> Response {
    let Some(Js(body)) = body else { return bad("Invalid request body") };
    let cfg = state.ctl.config();
    if same(&body.username, &cfg.web_username) & same(&body.password, &cfg.web_password) {
        let token = state.sessions.create();
        tracing::info!("Web login successful for user: {}", body.username);
        ([(header::SET_COOKIE, cookie(&token, SESSION_TTL.as_secs()))], Json(json!({ "success": true, "token": token, "username": cfg.web_username })))
            .into_response()
    } else {
        tracing::warn!("Web login failed for user: {}", body.username);
        // slows password guessing down
        tokio::time::sleep(Duration::from_millis(400)).await;
        fail(StatusCode::UNAUTHORIZED, "Invalid credentials")
    }
}

pub async fn logout(State(state): State<AppState>, headers: HeaderMap) -> Response {
    for t in [bearer_token(&headers), cookie_token(&headers)].into_iter().flatten() {
        state.sessions.remove(&t);
    }
    ([(header::SET_COOKIE, cookie("", 0))], Json(json!({ "success": true }))).into_response()
}

pub async fn check(State(state): State<AppState>) -> Response {
    let cfg = state.ctl.config();
    reply(json!({ "authenticated": true, "username": cfg.web_username, "authRequired": !cfg.web_password.is_empty() }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CredentialsBody {
    #[serde(default)]
    username: String,
    #[serde(default)]
    password: String,
    #[serde(default)]
    current_password: String,
}

pub async fn credentials(State(state): State<AppState>, body: Option<Js<CredentialsBody>>) -> Response {
    let Some(Js(body)) = body else { return bad("Invalid request body") };
    let mut cfg = state.ctl.config();
    if !same(&body.current_password, &cfg.web_password) {
        return fail(StatusCode::FORBIDDEN, "Current password incorrect");
    }
    if !body.username.is_empty() {
        cfg.web_username = body.username;
    }
    if !body.password.is_empty() {
        cfg.web_password = body.password;
    }
    let user = cfg.web_username.clone();
    if let Err(e) = state.ctl.set_config(cfg).await {
        return bad(e);
    }
    state.sessions.clear();
    tracing::info!("Web credentials updated. Username: {user}");
    reply(json!({ "success": true, "message": "Credentials updated. Please log in again." }))
}
