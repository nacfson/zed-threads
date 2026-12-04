use crate::core::model::DriverKind;
use crate::core::store::LosslessEventCursor;
use crate::mcp::auth::{auth_middleware, AuthState};
use crate::mcp::tools::{BrokerMcpHandler, BrokerRuntime};
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{HeaderValue, StatusCode};
use axum::middleware;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine as _;
use futures_util::stream::Stream;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use serde::Deserialize;
use serde_json::{json, Value};
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast;

#[derive(Clone)]
pub struct HttpAppState {
    pub runtime: BrokerRuntime,
}

#[derive(Deserialize)]
pub struct AttachQuery {
    #[serde(default = "default_from_seq")]
    pub from_seq: u64,
    #[serde(default)]
    pub from_offset: u64,
    #[serde(default, deserialize_with = "deserialize_query_bool")]
    pub bind: bool,
}

fn default_from_seq() -> u64 {
    1
}

fn deserialize_query_bool<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = String::deserialize(deserializer)?;
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" | "" => Ok(false),
        other => Err(serde::de::Error::custom(format!(
            "invalid boolean query value: {other}"
        ))),
    }
}

#[derive(Deserialize)]
pub struct UiClaimBody {
    #[serde(default)]
    pub cwd: Option<String>,
}

#[derive(Deserialize)]
pub struct ToolCallBody {
    #[serde(default)]
    pub arguments: Value,
    #[serde(default)]
    pub bypass_governance: bool,
}

#[derive(Deserialize)]
pub struct PtyInputBody {
    #[serde(default)]
    pub data_b64: Option<String>,
    #[serde(default)]
    pub data_hex: Option<String>,
}

#[derive(Deserialize)]
pub struct PtyResizeBody {
    pub cols: u16,
    pub rows: u16,
}

/// Build the single loopback `axum` Router.
/// Deliberately exposes ZERO approval-resolve routes over HTTP/MCP.
pub fn build_router(runtime: BrokerRuntime, auth: AuthState) -> Router {
    let mcp_runtime = runtime.clone();
    let mut mcp_config = StreamableHttpServerConfig::default();
    mcp_config.sse_keep_alive = Some(Duration::from_secs(15));
    mcp_config.json_response = true;
    let mcp_service = StreamableHttpService::new(
        move || {
            Ok(BrokerMcpHandler {
                runtime: mcp_runtime.clone(),
            })
        },
        Arc::new(LocalSessionManager::default()),
        mcp_config,
    );

    let app_state = HttpAppState { runtime };

    let protected = Router::new()
        .nest_service("/mcp", mcp_service)
        .route("/api/tool/{name}", post(handle_tool_call))
        .route("/ui/claim", post(handle_ui_claim))
        .route("/sessions/{id}/attach", get(handle_attach_sse))
        .route("/sessions/{id}/pty-input", post(handle_pty_input))
        .route("/sessions/{id}/pty-resize", post(handle_pty_resize))
        .with_state(app_state)
        .layer(middleware::from_fn_with_state(auth, auth_middleware));

    Router::new()
        .route("/health", get(handle_health))
        .merge(protected)
}

async fn handle_health() -> impl IntoResponse {
    Json(json!({
        "ok": true,
        "version": env!("CARGO_PKG_VERSION"),
        "pid": std::process::id(),
    }))
}

async fn handle_tool_call(
    State(state): State<HttpAppState>,
    AxumPath(name): AxumPath<String>,
    Json(body): Json<ToolCallBody>,
) -> Response {
    // HTTP callers can never bypass governance.
    let _ = body.bypass_governance;
    match state.runtime.call_tool(&name, &body.arguments, false).await {
        Ok(data) => (StatusCode::OK, Json(data)).into_response(),
        Err(err) => {
            let status = match err {
                crate::core::model::BrokerError::NotFound(_) => StatusCode::NOT_FOUND,
                crate::core::model::BrokerError::PermissionDenied(_) => StatusCode::FORBIDDEN,
                crate::core::model::BrokerError::Conflict(_) => StatusCode::CONFLICT,
                crate::core::model::BrokerError::CapacityExceeded(_) => {
                    StatusCode::TOO_MANY_REQUESTS
                }
                _ => StatusCode::BAD_REQUEST,
            };
            (
                status,
                Json(json!({ "ok": false, "error": err.to_string() })),
            )
                .into_response()
        }
    }
}

async fn handle_ui_claim(
    State(state): State<HttpAppState>,
    Json(body): Json<UiClaimBody>,
) -> impl IntoResponse {
    let cwd = body
        .cwd
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    let outcome = state.runtime.ui.claim_terminal_init(&cwd);
    Json(json!({
        "ok": true,
        "claimed": outcome.claimed,
        "session_id": outcome.session_id,
        "title": outcome.title,
    }))
}

async fn handle_attach_sse(
    State(state): State<HttpAppState>,
    AxumPath(session_id): AxumPath<String>,
    Query(q): Query<AttachQuery>,
) -> Response {
    let guard = match state.runtime.try_acquire_subscriber() {
        Ok(g) => g,
        Err(e) => {
            return (
                StatusCode::TOO_MANY_REQUESTS,
                Json(json!({ "ok": false, "error": e.to_string() })),
            )
                .into_response();
        }
    };

    let session = match state.runtime.core.store.get_session(&session_id) {
        Ok(Some(s)) => s,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                Json(json!({ "ok": false, "error": format!("session {session_id} not found") })),
            )
                .into_response();
        }
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "ok": false, "error": e.to_string() })),
            )
                .into_response();
        }
    };

    if q.bind {
        state.runtime.ui.mark_bound(&session_id);
    }

    if matches!(session.driver, DriverKind::PtyShell | DriverKind::PtyTui) {
        let store = state.runtime.core.store.clone();
        let rx = store.subscribe_pty(&session_id);
        let initial = store
            .read_pty_bytes_from(&session_id, q.from_offset, 0)
            .ok();
        let stream = pty_sse_stream(rx, initial.map(|p| p.data).unwrap_or_default(), guard);
        let mut resp = Sse::new(stream)
            .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
            .into_response();
        resp.headers_mut()
            .insert("x-broker-session-mode", HeaderValue::from_static("pty"));
        return resp;
    }

    let cursor = match LosslessEventCursor::open(
        state.runtime.core.store.clone(),
        &session_id,
        q.from_seq,
    ) {
        Ok(c) => c,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "ok": false, "error": e.to_string() })),
            )
                .into_response();
        }
    };

    let stream = events_sse_stream(cursor, guard);
    let mut resp = Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
        .into_response();
    resp.headers_mut()
        .insert("x-broker-session-mode", HeaderValue::from_static("events"));
    resp
}

fn events_sse_stream(
    mut cursor: LosslessEventCursor,
    guard: crate::mcp::tools::SubscriberGuard,
) -> impl Stream<Item = std::result::Result<Event, Infallible>> {
    let (tx, rx) = tokio::sync::mpsc::channel::<std::result::Result<Event, Infallible>>(64);
    tokio::spawn(async move {
        let _keep_guard = guard;
        while let Ok(Some(ev)) = cursor.next_event().await {
            let is_deleted = ev.kind == crate::core::model::EventKind::SessionStateChanged
                && ev.payload.get("state").and_then(Value::as_str) == Some("deleted");
            let id = ev.seq.to_string();
            let data = serde_json::to_string(&ev).unwrap_or_default();
            if tx
                .send(Ok(Event::default().id(id).data(data)))
                .await
                .is_err()
            {
                break;
            }
            if is_deleted {
                break;
            }
        }
    });
    tokio_stream::wrappers::ReceiverStream::new(rx)
}

fn pty_sse_stream(
    mut rx: broadcast::Receiver<Vec<u8>>,
    initial: Vec<u8>,
    guard: crate::mcp::tools::SubscriberGuard,
) -> impl Stream<Item = std::result::Result<Event, Infallible>> {
    let (tx, out_rx) = tokio::sync::mpsc::channel::<std::result::Result<Event, Infallible>>(64);
    tokio::spawn(async move {
        let _keep_guard = guard;
        if !initial.is_empty() {
            let payload = json!({ "bytes": initial }).to_string();
            if tx
                .send(Ok(Event::default().event("pty").data(payload)))
                .await
                .is_err()
            {
                return;
            }
        }
        loop {
            match rx.recv().await {
                Ok(chunk) => {
                    let payload = json!({ "bytes": chunk }).to_string();
                    if tx
                        .send(Ok(Event::default().event("pty").data(payload)))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    });
    tokio_stream::wrappers::ReceiverStream::new(out_rx)
}

async fn handle_pty_input(
    State(state): State<HttpAppState>,
    AxumPath(session_id): AxumPath<String>,
    Json(body): Json<PtyInputBody>,
) -> Response {
    let bytes = match decode_pty_input(&body) {
        Ok(b) => b,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "ok": false, "error": e })),
            )
                .into_response()
        }
    };
    match state.runtime.pty.write_input(&session_id, &bytes) {
        Ok(()) => (StatusCode::OK, Json(json!({ "ok": true }))).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn handle_pty_resize(
    State(state): State<HttpAppState>,
    AxumPath(session_id): AxumPath<String>,
    Json(body): Json<PtyResizeBody>,
) -> Response {
    match state.runtime.pty.resize(&session_id, body.cols, body.rows) {
        Ok(()) => (StatusCode::OK, Json(json!({ "ok": true }))).into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": e.to_string() })),
        )
            .into_response(),
    }
}

fn decode_pty_input(body: &PtyInputBody) -> std::result::Result<Vec<u8>, String> {
    match (&body.data_b64, &body.data_hex) {
        (Some(_), Some(_)) => Err("provide either data_b64 or data_hex, not both".to_string()),
        (None, None) => Err("missing data_b64 or data_hex".to_string()),
        (Some(b64), None) => decode_base64(b64),
        (None, Some(hex)) => decode_hex(hex),
    }
}

fn decode_base64(s: &str) -> std::result::Result<Vec<u8>, String> {
    let trimmed = s.trim();
    base64::engine::general_purpose::STANDARD
        .decode(trimmed)
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(trimmed))
        .map_err(|e| format!("invalid base64 payload: {e}"))
}

fn decode_hex(s: &str) -> std::result::Result<Vec<u8>, String> {
    let trimmed = s.trim();
    if !trimmed.len().is_multiple_of(2) {
        return Err("invalid hex payload length".to_string());
    }
    (0..trimmed.len())
        .step_by(2)
        .map(|i| {
            u8::from_str_radix(&trimmed[i..i + 2], 16).map_err(|e| format!("invalid hex: {e}"))
        })
        .collect()
}
