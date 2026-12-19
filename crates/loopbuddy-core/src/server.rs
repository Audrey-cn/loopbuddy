use axum::{
    Json, Router,
    body::Body,
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use futures_util::TryStreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, RwLock, oneshot};
use tracing::{info, warn};

use crate::config::{BridgeConfig, Variant};
use crate::error::{BridgeError, Result};
use crate::sse::aggregate_sse_stream;
use crate::upstream::WorkBuddyClient;

/// Live request/error metrics for the local HTTP bridge.
#[derive(Debug, Default)]
pub struct BridgeMetrics {
    pub requests_total: AtomicU64,
    pub chat_requests: AtomicU64,
    pub errors_total: AtomicU64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MetricsSnapshot {
    pub requests_total: u64,
    pub chat_requests: u64,
    pub errors_total: u64,
}

impl BridgeMetrics {
    pub fn snapshot(&self) -> MetricsSnapshot {
        MetricsSnapshot {
            requests_total: self.requests_total.load(Ordering::Relaxed),
            chat_requests: self.chat_requests.load(Ordering::Relaxed),
            errors_total: self.errors_total.load(Ordering::Relaxed),
        }
    }
}

/// Shared state injected into the Axum router.
#[derive(Clone)]
pub struct AppState {
    pub config: Arc<RwLock<BridgeConfig>>,
    pub client: WorkBuddyClient,
    pub metrics: Arc<BridgeMetrics>,
}

/// Builds the Axum router with loopback Host/Origin protection and Bearer auth on `/v1/*`.
pub fn build_router(state: AppState) -> Router {
    let v1_routes = Router::new()
        .route("/models", get(handle_models))
        .route("/chat/completions", post(handle_chat_completions))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            require_bearer_auth,
        ));

    Router::new()
        .route("/health", get(handle_health))
        .route("/status", get(handle_status))
        .nest("/v1", v1_routes)
        .layer(middleware::from_fn(guard_loopback_host_and_origin))
        .with_state(state)
}

/// Rejects DNS-rebinding `Host` headers and non-loopback browser `Origin` headers.
async fn guard_loopback_host_and_origin(
    req: Request,
    next: Next,
) -> std::result::Result<Response, BridgeError> {
    if let Some(host) = req.headers().get(header::HOST).and_then(|v| v.to_str().ok())
        && !is_loopback_host(host)
    {
        return Err(BridgeError::Forbidden(format!(
            "non-loopback Host header rejected: {host}"
        )));
    }

    if let Some(origin) = req
        .headers()
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        && !is_allowed_origin(origin)
    {
        return Err(BridgeError::Forbidden(format!(
            "non-loopback Origin header rejected: {origin}"
        )));
    }

    Ok(next.run(req).await)
}

fn is_loopback_host(host: &str) -> bool {
    let trimmed = host.trim().to_ascii_lowercase();
    let bare = if let Some(rest) = trimmed.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        trimmed.split(':').next().unwrap_or("")
    };
    matches!(bare, "127.0.0.1" | "localhost" | "::1")
}

fn is_allowed_origin(origin: &str) -> bool {
    let trimmed = origin.trim().to_ascii_lowercase();
    if trimmed == "null" || trimmed.starts_with("tauri://") || trimmed.starts_with("http://tauri.localhost") {
        return true;
    }
    let without_scheme = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))
        .unwrap_or("");
    if without_scheme.is_empty() {
        return false;
    }
    let host_port = without_scheme.split('/').next().unwrap_or("");
    is_loopback_host(host_port)
}

/// Constant-time comparison to avoid leaking local API key bytes via timing.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

async fn require_bearer_auth(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> std::result::Result<Response, BridgeError> {
    let expected = state.config.read().await.api_key.clone();
    let provided = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| {
            let trimmed = s.trim();
            trimmed
                .strip_prefix("Bearer ")
                .or_else(|| trimmed.strip_prefix("bearer "))
        })
        .map(str::trim);

    match provided {
        Some(token) if constant_time_eq(token.as_bytes(), expected.as_bytes()) => {
            Ok(next.run(req).await)
        }
        _ => {
            state.metrics.errors_total.fetch_add(1, Ordering::Relaxed);
            Err(BridgeError::Unauthorized(
                "missing or invalid Bearer API key".to_string(),
            ))
        }
    }
}

async fn handle_health() -> impl IntoResponse {
    Json(json!({
        "ok": true,
        "service": "loopbuddy",
        "version": env!("CARGO_PKG_VERSION"),
    }))
}

async fn handle_status(State(state): State<AppState>) -> impl IntoResponse {
    let cfg = state.config.read().await.clone();
    let metrics = state.metrics.snapshot();
    Json(json!({
        "ok": true,
        "variant": cfg.variant.as_str(),
        "base_url": cfg.base_url(),
        "port": cfg.port,
        "metrics": metrics,
    }))
}

async fn handle_models(State(state): State<AppState>) -> Result<Response> {
    state.metrics.requests_total.fetch_add(1, Ordering::Relaxed);
    let variant = state.config.read().await.variant;

    let models = match state.client.fetch_models(variant).await {
        Ok(m) => m,
        Err(err) => {
            state.metrics.errors_total.fetch_add(1, Ordering::Relaxed);
            return Err(err);
        }
    };

    let created = chrono::Utc::now().timestamp();
    let data: Vec<Value> = models
        .into_iter()
        .map(|m| {
            json!({
                "id": m.id,
                "object": "model",
                "created": created,
                "owned_by": m.vendor.unwrap_or_else(|| "workbuddy".to_string()),
                "name": m.name,
                "max_input_tokens": m.max_input_tokens,
                "max_output_tokens": m.max_output_tokens,
                "description": m.description,
                "rate": m.rate,
                "effective_rate": m.effective_rate,
                "discount_active": m.discount_active,
                "badges": m.badges,
                "is_free": m.is_free,
            })
        })
        .collect();

    Ok(Json(json!({
        "object": "list",
        "data": data,
    }))
    .into_response())
}

async fn handle_chat_completions(
    State(state): State<AppState>,
    Json(payload): Json<Value>,
) -> Result<Response> {
    state.metrics.requests_total.fetch_add(1, Ordering::Relaxed);
    state.metrics.chat_requests.fetch_add(1, Ordering::Relaxed);

    if !payload.is_object() {
        state.metrics.errors_total.fetch_add(1, Ordering::Relaxed);
        return Err(BridgeError::BadRequest(
            "request body must be a JSON object".to_string(),
        ));
    }

    let client_wants_stream = payload
        .get("stream")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let requested_model = payload
        .get("model")
        .and_then(Value::as_str)
        .map(str::to_string);

    let variant: Variant = state.config.read().await.variant;
    let upstream_resp = match state.client.chat_stream(variant, payload).await {
        Ok(r) => r,
        Err(err) => {
            state.metrics.errors_total.fetch_add(1, Ordering::Relaxed);
            return Err(err);
        }
    };

    if client_wants_stream {
        let byte_stream = upstream_resp
            .bytes_stream()
            .map_err(std::io::Error::other);

        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/event-stream; charset=utf-8"),
        );
        headers.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("no-cache, no-transform"),
        );
        headers.insert(
            header::HeaderName::from_static("x-accel-buffering"),
            HeaderValue::from_static("no"),
        );

        let body = Body::from_stream(byte_stream);
        return Ok((StatusCode::OK, headers, body).into_response());
    }

    let aggregated = match aggregate_sse_stream(upstream_resp.bytes_stream(), requested_model).await {
        Ok(v) => v,
        Err(err) => {
            state.metrics.errors_total.fetch_add(1, Ordering::Relaxed);
            return Err(err);
        }
    };

    Ok(Json(aggregated).into_response())
}

struct RunningServer {
    port: u16,
    shutdown_tx: Option<oneshot::Sender<()>>,
    join_handle: tokio::task::JoinHandle<()>,
}

/// Lifecycle controller for the loopback HTTP server, safe to share across Tauri commands and CLI.
#[derive(Clone)]
pub struct ServerHandle {
    state: AppState,
    inner: Arc<Mutex<Option<RunningServer>>>,
}

impl ServerHandle {
    pub fn new(state: AppState) -> Self {
        Self {
            state,
            inner: Arc::new(Mutex::new(None)),
        }
    }

    pub fn app_state(&self) -> &AppState {
        &self.state
    }

    pub async fn is_running(&self) -> bool {
        let mut guard = self.inner.lock().await;
        if let Some(running) = guard.as_ref()
            && running.join_handle.is_finished()
        {
            *guard = None;
            return false;
        }
        guard.is_some()
    }

    pub async fn bound_port(&self) -> Option<u16> {
        let guard = self.inner.lock().await;
        guard.as_ref().map(|r| r.port)
    }

    /// Starts the loopback HTTP server on `127.0.0.1:<config.port>`.
    /// Idempotent if already running on the same port.
    pub async fn start(&self) -> Result<u16> {
        let port = self.state.config.read().await.port;
        let mut guard = self.inner.lock().await;

        if let Some(running) = guard.as_ref() {
            if !running.join_handle.is_finished() && running.port == port {
                return Ok(running.port);
            }
            if let Some(mut prev) = guard.take() {
                if let Some(tx) = prev.shutdown_tx.take() {
                    let _ = tx.send(());
                }
                let _ = prev.join_handle.await;
            }
        }

        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
        let listener = TcpListener::bind(addr).await.map_err(|err| {
            BridgeError::Server(format!("failed to bind {addr}: {err}"))
        })?;
        let actual_port = listener.local_addr()?.port();
        let router = build_router(self.state.clone());
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();

        let join_handle = tokio::spawn(async move {
            info!("loopbuddy listening on http://127.0.0.1:{actual_port}/v1");
            let server = axum::serve(listener, router).with_graceful_shutdown(async {
                let _ = shutdown_rx.await;
            });
            if let Err(err) = server.await {
                warn!("loopbuddy HTTP server exited with error: {err}");
            }
        });

        *guard = Some(RunningServer {
            port: actual_port,
            shutdown_tx: Some(shutdown_tx),
            join_handle,
        });

        Ok(actual_port)
    }

    /// Gracefully stops the loopback HTTP server if running.
    pub async fn stop(&self) -> Result<()> {
        let prev = {
            let mut guard = self.inner.lock().await;
            guard.take()
        };

        if let Some(mut running) = prev {
            if let Some(tx) = running.shutdown_tx.take() {
                let _ = tx.send(());
            }
            let _ = running.join_handle.await;
            info!("loopbuddy stopped");
        }

        Ok(())
    }

    /// Restarts the server (e.g. after a port change).
    pub async fn restart(&self) -> Result<u16> {
        self.stop().await?;
        self.start().await
    }
}
