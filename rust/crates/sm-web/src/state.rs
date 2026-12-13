use crate::{auth::Sessions, files::Jobs, preview::ThumbCache, ws::Hub};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};
use sm_core::control::Control;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// Shared by every handler. Cheap to clone.
#[derive(Clone)]
pub struct AppState {
    pub ctl: Arc<dyn Control>,
    pub shutdown: CancellationToken,
    pub(crate) sessions: Arc<Sessions>,
    pub(crate) hub: Arc<Hub>,
    pub(crate) jobs: Arc<Jobs>,
    pub(crate) thumbs: Arc<ThumbCache>,
}

impl AppState {
    pub fn new(ctl: Arc<dyn Control>, shutdown: CancellationToken) -> Self {
        Self {
            ctl,
            shutdown,
            sessions: Arc::new(Sessions::default()),
            hub: Arc::new(Hub::new()),
            jobs: Arc::new(Jobs::default()),
            thumbs: Arc::new(ThumbCache::default()),
        }
    }
}

/// JSON request body. Unlike `axum::Json` it does not look at the
/// Content-Type (the C++ server did not either, and clients send
/// text/plain to avoid a CORS preflight), and as `Option<Js<T>>` a body
/// that does not parse is `None`, so the handler answers with its own
/// JSON error instead of axum's plain-text rejection.
pub(crate) struct Js<T>(pub T);

impl<S: Send + Sync, T: serde::de::DeserializeOwned> axum::extract::OptionalFromRequest<S> for Js<T> {
    type Rejection = std::convert::Infallible;

    async fn from_request(req: axum::extract::Request, state: &S) -> Result<Option<Self>, Self::Rejection> {
        use axum::extract::FromRequest;
        let Ok(bytes) = bytes::Bytes::from_request(req, state).await else { return Ok(None) };
        Ok(serde_json::from_slice(&bytes).ok().map(Js))
    }
}

pub(crate) fn fail(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(json!({ "error": msg.into() }))).into_response()
}

pub(crate) fn bad(msg: impl Into<String>) -> Response {
    fail(StatusCode::BAD_REQUEST, msg)
}

pub(crate) fn ok(msg: impl Into<String>) -> Response {
    Json(json!({ "success": true, "message": msg.into() })).into_response()
}

pub(crate) fn reply(v: Value) -> Response {
    Json(v).into_response()
}

/// `Control` result to an HTTP answer.
pub(crate) fn done(r: Result<(), String>, msg: &str) -> Response {
    match r {
        Ok(()) => ok(msg),
        Err(e) => bad(e),
    }
}

pub(crate) fn done_msg(r: Result<String, String>) -> Response {
    match r {
        Ok(m) => ok(m),
        Err(e) => bad(e),
    }
}
