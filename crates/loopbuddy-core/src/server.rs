mod listener;

use crate::usage::{Outcome, UsageWriter, token_count};
use axum::Extension;
use axum::{
    Json, Router,
    body::Body,
    extract::{FromRequest, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use futures_util::{Stream, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, RwLock, oneshot};
use tokio::time::{Duration, timeout};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::config::{BridgeConfig, ConfigStore};
use crate::error::{BridgeError, Result};
use crate::sse::{SseObserver, aggregate_sse_stream_with_usage};
use crate::upstream::WorkBuddyClient;

/// Live metrics cover requests entering the two API handlers, including invalid JSON.
/// Requests rejected by the outer middleware and health checks are excluded.
#[derive(Debug, Default)]
pub struct BridgeMetrics {
    pub requests_total: AtomicU64,
    pub chat_requests: AtomicU64,
    pub errors_total: AtomicU64,
    recent: std::sync::Mutex<RecentModels>,
}

// Opt-in desktop-only list. Never retain arbitrary model strings supplied by clients.
#[derive(Debug, Default)]
struct RecentModels {
    generation: u64,
    catalog: std::collections::HashSet<String>,
    used: Vec<String>,
}

impl RecentModels {
    fn record(&mut self, generation: u64, model: String) {
        if generation == self.generation && self.catalog.contains(&model) {
            self.used.retain(|id| id != &model);
            self.used.insert(0, model);
            self.used.truncate(3);
        }
    }
}

impl BridgeMetrics {
    pub fn set_catalog(&self, ids: impl Iterator<Item = String>) {
        let mut list = self.recent.lock().unwrap_or_else(|e| e.into_inner());
        list.catalog = ids.collect();
        if list.catalog.is_empty() {
            list.generation = list.generation.wrapping_add(1);
            list.used.clear();
        }
    }

    pub fn recent_models(&self) -> Vec<String> {
        self.recent
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .used
            .clone()
    }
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
            errors_total: self.errors_total.load(Ordering::Acquire),
            chat_requests: self.chat_requests.load(Ordering::Acquire),
            requests_total: self.requests_total.load(Ordering::Relaxed),
        }
    }
}

/// Shared state injected into the Axum router.
#[derive(Clone)]
pub struct AppState {
    pub(crate) local_model: Option<crate::local_model::LocalModel>,
    pub(crate) store: ConfigStore,
    pub config: Arc<RwLock<BridgeConfig>>,
    pub client: WorkBuddyClient,
    pub metrics: Arc<BridgeMetrics>,
}

/// Builds the Axum router with loopback Host/Origin protection and Bearer auth on `/v1/*`.
pub fn build_router(state: AppState) -> Router {
    router_for_listener(state, CancellationToken::new()).0
}

fn router_for_listener(
    state: AppState,
    stop: CancellationToken,
) -> (Router, oneshot::Receiver<()>) {
    let (writer, flushed) = UsageWriter::start(state.store.clone());
    let v1_routes = Router::new()
        .route("/models", get(handle_models))
        .route("/chat/completions", post(handle_chat_completions))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            require_bearer_auth,
        ));

    let router = Router::new()
        .route("/health", get(handle_health))
        .route("/status", get(handle_status))
        .nest("/v1", v1_routes)
        .layer(middleware::from_fn(guard_loopback_host_and_origin))
        .layer(Extension(stop))
        .layer(Extension(writer))
        .with_state(state);
    (router, flushed)
}

/// Rejects DNS-rebinding `Host` headers and non-loopback browser `Origin` headers.
async fn guard_loopback_host_and_origin(
    req: Request,
    next: Next,
) -> std::result::Result<Response, BridgeError> {
    if let Some(host) = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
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
    if trimmed == "null"
        || trimmed.starts_with("tauri://")
        || trimmed.starts_with("http://tauri.localhost")
    {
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
        _ => Err(BridgeError::Unauthorized(
            "missing or invalid Bearer API key".to_string(),
        )),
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
        "service": "loopbuddy",
        "version": env!("CARGO_PKG_VERSION"),
        "variant": cfg.variant.as_str(),
        "base_url": cfg.base_url(),
        "port": cfg.port,
        "metrics": metrics,
        "local_model_port": state.local_model.as_ref().map(|model|model.port),
    }))
}

async fn handle_models(
    State(state): State<AppState>,
    Extension(stop): Extension<CancellationToken>,
) -> Result<Response> {
    state.metrics.requests_total.fetch_add(1, Ordering::Relaxed);
    let result = tokio::select! {
        biased;
        _ = stop.cancelled() => return Err(BridgeError::Server("server stopping".into())),
        result = timeout(Duration::from_secs(30), model_catalog(&state)) =>
            result.unwrap_or_else(|_| Err(BridgeError::Upstream {
                status: 504,
                message: "model directory timed out".into(),
            })),
    };
    match result {
        Ok(data) => Ok(Json(data).into_response()),
        Err(err) => {
            state.metrics.errors_total.fetch_add(1, Ordering::Release);
            Err(err)
        }
    }
}

async fn model_catalog(state: &AppState) -> Result<Value> {
    if let Some(local) = &state.local_model {
        return local.models().await;
    }
    let variant = state.config.read().await.variant;
    let models = state.client.fetch_models(variant).await?;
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
                "discount_end_at": m.discount_end_at,
                "badges": m.badges,
                "is_free": m.is_free,
                "supports_tools":m.supports_tools,
                "supports_vision":m.supports_vision,
                "supports_reasoning":m.supports_reasoning,
                "next_change_at":m.next_change_at,
            })
        })
        .collect();

    Ok(json!({"object":"list", "data":data}))
}

const RESPONSE_WAIT: Duration = Duration::from_secs(120);
const DRAIN_WAIT: Duration = Duration::from_secs(3);

// A request owns this guard until the final event or the downstream connection is dropped.
struct ChatReceipt {
    metrics: Arc<BridgeMetrics>,
    writer: UsageWriter,
    tokens: Option<u64>,
    recorded: bool,
    model: Option<(u64, String)>,
}

impl ChatReceipt {
    fn start(metrics: Arc<BridgeMetrics>, writer: UsageWriter) -> Self {
        metrics.requests_total.fetch_add(1, Ordering::Relaxed);
        metrics.chat_requests.fetch_add(1, Ordering::Release);
        Self {
            metrics,
            writer,
            tokens: None,
            recorded: false,
            model: None,
        }
    }

    fn observe_usage(&mut self, usage: &Value) {
        if let Some(count) = token_count(usage) {
            self.tokens = Some(count);
        }
    }

    fn finish(&mut self, outcome: Outcome) {
        if self.recorded {
            return;
        }
        self.recorded = true;
        if matches!(outcome, Outcome::Failed) {
            self.metrics.errors_total.fetch_add(1, Ordering::Release);
        }
        if matches!(outcome, Outcome::Completed)
            && let Some((generation, id)) = self.model.take()
        {
            self.metrics
                .recent
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .record(generation, id);
        }
        self.writer.submit(outcome, self.tokens);
    }

    fn failure(&mut self, err: BridgeError) -> BridgeError {
        self.finish(Outcome::Failed);
        err
    }
}

impl Drop for ChatReceipt {
    fn drop(&mut self) {
        self.finish(Outcome::Cancelled);
    }
}

async fn handle_chat_completions(
    State(state): State<AppState>,
    Extension(stop): Extension<CancellationToken>,
    Extension(writer): Extension<UsageWriter>,
    request: Request,
) -> Result<Response> {
    let mut receipt = ChatReceipt::start(state.metrics.clone(), writer);
    // Extract inside the handler so failed/abandoned uploads share normal accounting.
    let body = tokio::select! {
        biased;
        _ = stop.cancelled() => return Err(BridgeError::Server("server stopping".into())),
        body = timeout(RESPONSE_WAIT, Json::<Value>::from_request(request, &state)) => body,
    };
    let payload = match body {
        Ok(Ok(Json(payload))) => payload,
        other => {
            let status = match other {
                Ok(Err(rejection)) => rejection.status(),
                _ => StatusCode::REQUEST_TIMEOUT,
            };
            let detail = match status {
                StatusCode::PAYLOAD_TOO_LARGE => "request body too large",
                StatusCode::UNSUPPORTED_MEDIA_TYPE => "expected application/json",
                StatusCode::REQUEST_TIMEOUT => "request body timed out",
                _ => "invalid JSON request body",
            };
            let error = receipt.failure(BridgeError::BadRequest(detail.into()));
            return Ok((status, error).into_response());
        }
    };
    if !payload.is_object() {
        return Err(receipt.failure(BridgeError::BadRequest(
            "request body must be a JSON object".to_string(),
        )));
    }
    let client_wants_stream = payload["stream"].as_bool().unwrap_or(false);
    let requested_model = payload["model"].as_str().map(str::to_string);
    receipt.model = requested_model.as_ref().and_then(|id| {
        let list = state
            .metrics
            .recent
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        list.catalog
            .contains(id)
            .then(|| (list.generation, id.clone()))
    });
    let variant = state.config.read().await.variant;
    let upstream = tokio::select! {
        biased;
        _ = stop.cancelled() => return Err(BridgeError::Server("server stopping".into())),
        result = timeout(RESPONSE_WAIT, async {
            match &state.local_model {
                Some(local) => local.chat_stream(payload).await,
                None => state.client.chat_stream(variant, payload).await,
            }
        }) =>
            result.unwrap_or_else(|_|Err(BridgeError::Upstream { status:504,message:"upstream response timed out".into() }))
                .map_err(|e|receipt.failure(e))?,
    };
    let bytes = upstream.bytes_stream();
    // Bound each idle gap, not the duration of a long, productive answer.
    let timed = futures_util::stream::unfold(Box::pin(bytes), |mut stream| async move {
        let item = match timeout(RESPONSE_WAIT, stream.next()).await {
            Ok(Some(result)) => result.map_err(std::io::Error::other),
            Ok(None) => return None,
            Err(_) => Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "idle upstream",
            )),
        };
        Some((item, stream))
    });

    if !client_wants_stream {
        let aggregated = tokio::select! {
            biased;
            _ = stop.cancelled() => return Err(BridgeError::Server("server stopping".into())),
            result = aggregate_sse_stream_with_usage(Box::pin(timed), requested_model, |usage| receipt.observe_usage(usage)) => result,
        }.map_err(|err|receipt.failure(err))?;
        receipt.finish(Outcome::Completed);
        return Ok(Json(aggregated).into_response());
    }
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream; charset=utf-8"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-cache, no-transform"),
    );
    headers.insert("x-accel-buffering", HeaderValue::from_static("no"));
    let body = Body::from_stream(observe(Box::pin(timed), receipt, stop));
    Ok((StatusCode::OK, headers, body).into_response())
}

fn observe<S>(
    stream: S,
    receipt: ChatReceipt,
    stop: CancellationToken,
) -> impl Stream<Item = std::io::Result<bytes::Bytes>>
where
    S: Stream<Item = std::io::Result<bytes::Bytes>> + Unpin,
{
    // A well-formed stream, including an explicit SSE error, passes through unchanged.
    // A malformed frame or premature EOF must not masquerade as a clean HTTP body.
    let initial = Some((stream, receipt, SseObserver::default()));
    futures_util::stream::unfold(initial, move |state| {
        let stop = stop.clone();
        async move {
            use std::io::{Error, ErrorKind};
            let (mut stream, mut receipt, mut parser) = state?;
            let item = tokio::select! {
                biased;
                _ = stop.cancelled() => {
                    receipt.finish(Outcome::Cancelled);
                    return Some((Err(Error::new(ErrorKind::Interrupted, "server stopping")), None));
                }
                item = stream.next() => item,
            };
            let parsed = match &item {
                Some(Ok(chunk)) => parser.push_bytes(chunk),
                Some(Err(_)) => {
                    receipt.finish(Outcome::Failed);
                    return item.map(|data| (data, None));
                }
                None => parser.finish_in_place(),
            };
            if let Some(usage) = parser.usage() {
                receipt.observe_usage(usage);
            }
            if parsed.is_err() {
                receipt.finish(Outcome::Failed);
                if parser.has_explicit_error() {
                    return item.map(|data| (data, None));
                }
                let kind = if item.is_some() {
                    ErrorKind::InvalidData
                } else {
                    ErrorKind::UnexpectedEof
                };
                return Some((
                    Err(Error::new(kind, "invalid or incomplete SSE response")),
                    None,
                ));
            }
            if parser.is_done() {
                receipt.finish(Outcome::Completed);
                return item.map(|data| (data, None));
            }
            item.map(|data| (data, Some((stream, receipt, parser))))
        }
    })
}

struct RunningServer {
    port: u16,
    shutdown_tx: oneshot::Sender<()>,
    stop: CancellationToken,
    join_handle: tokio::task::JoinHandle<()>,
    flushed: oneshot::Receiver<()>,
}

impl RunningServer {
    async fn drain(mut self) {
        let _cancel_on_drop = self.stop.clone().drop_guard();
        let deadline = tokio::time::Instant::now() + DRAIN_WAIT;
        let _ = self.shutdown_tx.send(());
        // Reserve the last part of the bounded drain for cancellation and flushing.
        if timeout(
            DRAIN_WAIT - Duration::from_millis(600),
            &mut self.join_handle,
        )
        .await
        .is_err()
        {
            self.stop.cancel();
            if timeout(Duration::from_millis(200), &mut self.join_handle)
                .await
                .is_err()
            {
                self.join_handle.abort();
                warn!("grace period ended, stopped remaining requests");
            }
        }
        if !matches!(
            tokio::time::timeout_at(deadline, self.flushed).await,
            Ok(Ok(()))
        ) {
            warn!("daily usage writer did not flush before shutdown");
        }
    }
}

/// Serialize listener changes. Never wait for the old listener before binding its replacement.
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
        self.bound_port().await.is_some()
    }

    pub async fn bound_port(&self) -> Option<u16> {
        self.inner
            .lock()
            .await
            .as_ref()
            .filter(|r| !r.join_handle.is_finished())
            .map(|r| r.port)
    }

    async fn bind(port: u16) -> Result<TcpListener> {
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
        TcpListener::bind(addr)
            .await
            .map_err(|err| BridgeError::Server(format!("failed to bind {addr}: {err}")))
    }

    fn launch(&self, listener: TcpListener, port: u16) -> RunningServer {
        let stop = CancellationToken::new();
        let (router, flushed) = router_for_listener(self.state.clone(), stop.clone());
        let listener = listener::cancellable(listener, stop.clone());
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let join_handle = tokio::spawn(async move {
            info!("loopbuddy listening on http://127.0.0.1:{port}/v1");
            let server = axum::serve(listener, router).with_graceful_shutdown(async {
                let _ = shutdown_rx.await;
            });
            if let Err(err) = server.await {
                warn!("loopbuddy HTTP server exited with error: {err}");
            }
        });
        RunningServer {
            port,
            shutdown_tx,
            stop,
            join_handle,
            flushed,
        }
    }

    pub async fn start(&self) -> Result<u16> {
        let mut guard = self.inner.lock().await;
        if let Some(running) = guard.as_ref().filter(|r| !r.join_handle.is_finished()) {
            return Ok(running.port);
        }
        let port = self.state.config.read().await.port;
        let listener = Self::bind(port).await?;
        *guard = Some(self.launch(listener, port));
        Ok(port)
    }

    pub(crate) async fn change_port(&self, port: u16) -> Result<BridgeConfig> {
        if self
            .state
            .local_model
            .as_ref()
            .is_some_and(|local| local.port == port)
        {
            return Err(BridgeError::Config(
                "listen port is the local model port".into(),
            ));
        }
        let mut active = self.inner.lock().await;
        let mut cfg = self.state.config.write().await;
        if cfg.port == port {
            return Ok(cfg.clone());
        }
        let mut candidate = cfg.clone();
        candidate.port = port;
        candidate.validate()?;
        // Also validate a stopped service's new port, without turning the service on.
        let listener = Self::bind(port).await?;
        self.state.store.save_if_current(&cfg, &candidate)?;
        *cfg = candidate.clone();
        drop(cfg);
        if active
            .as_ref()
            .is_some_and(|r| !r.join_handle.is_finished())
        {
            let old = active.replace(self.launch(listener, port));
            if let Some(previous) = old {
                // Keep the lifecycle lock until A is free. B is already accepting
                // traffic, and an immediate B -> A switch or stop cannot race us.
                previous.drain().await;
            }
        }
        Ok(candidate)
    }

    pub async fn stop(&self) -> Result<()> {
        let mut guard = self.inner.lock().await;
        if let Some(prev) = guard.take() {
            prev.drain().await;
        }
        Ok(())
    }

    pub async fn restart(&self) -> Result<u16> {
        self.stop().await?;
        self.start().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use futures_util::stream;

    #[tokio::test]
    async fn stream_counts_completion_error_incomplete_eof_and_drop_once() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ConfigStore::with_dir(tmp.path());
        let metrics = Arc::new(BridgeMetrics::default());
        let (writer, flushed) = UsageWriter::start(store.clone());
        let receipt = || ChatReceipt::start(metrics.clone(), writer.clone());
        let sample = |frame: &'static str| {
            observe(
                stream::iter([Ok(Bytes::from_static(frame.as_bytes()))]),
                receipt(),
                CancellationToken::new(),
            )
        };
        let complete = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"total_tokens\":23}}\n\n",
            "data: [DONE]\n\n"
        );
        let wire = sample(complete).collect::<Vec<_>>().await;
        assert_eq!(wire[0].as_ref().unwrap().as_ref(), complete.as_bytes());
        let err = "data: {\"error\":{\"message\":\"busy\"}}\n\n";
        let forwarded = sample(err).collect::<Vec<_>>().await;
        assert_eq!(forwarded[0].as_ref().unwrap().as_ref(), err.as_bytes());
        let half = sample("data: {\"choices\":[{\"delta\":{\"content\":\"half\"}}]}\n\n")
            .collect::<Vec<_>>()
            .await;
        assert_eq!(
            half.last().unwrap().as_ref().unwrap_err().kind(),
            std::io::ErrorKind::UnexpectedEof
        );
        drop(sample("data: "));
        drop(writer);
        flushed.await.unwrap();
        let stats = store.usage().unwrap();
        assert_eq!(
            (
                stats.requests,
                stats.completed,
                stats.failed,
                stats.cancelled
            ),
            (4, 1, 2, 1)
        );
        assert_eq!((stats.known_tokens, stats.unknown_usage), (23, 3));
        assert_eq!(metrics.snapshot().errors_total, 2);
    }

    #[tokio::test]
    async fn truncated_done_is_not_forwarded_and_observed_tokens_survive_failure_and_drop() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ConfigStore::with_dir(tmp.path());
        let metrics = Arc::new(BridgeMetrics::default());
        let (writer, flushed) = UsageWriter::start(store.clone());
        let receipt = || ChatReceipt::start(metrics.clone(), writer.clone());
        const PART: &[u8] = b"data: {\"choices\":[{\"delta\":{\"content\":\"half\"}}],\"usage\":{\"total_tokens\":17}}\n\n";
        let invalid = Bytes::from([PART, b"data: [DONE]\n\n"].concat());
        let wire = observe(
            stream::iter([Ok(invalid)]),
            receipt(),
            CancellationToken::new(),
        )
        .collect::<Vec<_>>()
        .await;
        assert_eq!(wire.len(), 1);
        assert_eq!(
            wire[0].as_ref().unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );

        let broken = stream::iter([
            Ok(Bytes::from_static(PART)),
            Err(std::io::Error::other("connection interrupted")),
        ]);
        let wire = observe(broken, receipt(), CancellationToken::new())
            .collect::<Vec<_>>()
            .await;
        assert_eq!(wire[0].as_ref().unwrap().as_ref(), PART);
        assert!(wire[1].is_err());

        let partial = || stream::iter([Ok(Bytes::from_static(PART))]).chain(stream::pending());
        let mut disconnected = Box::pin(observe(partial(), receipt(), CancellationToken::new()));
        assert!(disconnected.next().await.unwrap().is_ok());
        drop(disconnected);

        let stop = CancellationToken::new();
        let mut cancelled = Box::pin(observe(partial(), receipt(), stop.clone()));
        assert!(cancelled.next().await.unwrap().is_ok());
        stop.cancel();
        assert_eq!(
            cancelled.next().await.unwrap().unwrap_err().kind(),
            std::io::ErrorKind::Interrupted
        );
        drop(cancelled);

        drop(writer);
        flushed.await.unwrap();
        let day = store.usage().unwrap();
        assert_eq!((day.failed, day.cancelled, day.completed), (2, 2, 0));
        assert_eq!((day.known_tokens, day.unknown_usage), (4 * 17, 0));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn locked_daily_file_does_not_block_terminal_frame_or_disconnect() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ConfigStore::with_dir(tmp.path());
        let metrics = Arc::new(BridgeMetrics::default());
        let (writer, flushed) = UsageWriter::start(store.clone());
        let lock = std::fs::File::create(tmp.path().join("usage.lock")).unwrap();
        lock.lock().unwrap();
        let receipt = || ChatReceipt::start(metrics.clone(), writer.clone());
        let data = Bytes::from_static(b"data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n");
        let wire = observe(
            stream::iter([Ok(data.clone())]),
            receipt(),
            CancellationToken::new(),
        )
        .collect::<Vec<_>>()
        .await;
        assert_eq!(wire[0].as_ref().unwrap(), &data);
        drop(receipt());
        assert!(!tmp.path().join("usage.json").exists());
        drop(lock);
        drop(writer);
        timeout(Duration::from_secs(2), flushed)
            .await
            .unwrap()
            .unwrap();
        let day = store.usage().unwrap();
        assert_eq!((day.completed, day.cancelled), (1, 1));
    }
}
