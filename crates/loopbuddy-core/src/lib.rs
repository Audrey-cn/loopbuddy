pub mod auth;
pub mod config;
pub mod crypto;
pub mod diagnostics;
pub mod error;
pub mod identity;
mod local_model;
pub mod normalize;
pub mod server;
pub mod sse;
pub mod upstream;
pub mod usage;
pub mod verify;

use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tokio::sync::RwLock;

use crate::auth::{AccountSummary, AuthStore};
use crate::config::{BridgeConfig, ConfigStore, Preferences, Variant, generate_api_key};
use crate::error::Result;
use crate::server::{AppState, BridgeMetrics, MetricsSnapshot, ServerHandle};
use crate::upstream::{CreditsInfo, ModelInfo, WorkBuddyClient};

/// Snapshot of the full bridge state exposed to the Tauri UI and CLI.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BridgeSnapshot {
    pub running: bool,
    pub variant: Variant,
    pub port: u16,
    pub base_url: String,
    pub api_key: String,
    pub auto_start: bool,
    pub preferences: Preferences,
    pub usage: Option<usage::DailyUsage>,
    pub metrics: MetricsSnapshot,
    pub account: Option<AccountSummary>,
    pub account_error: Option<String>,
}

/// High-level facade owning config persistence, WorkBuddy upstream client, and the Axum server.
#[derive(Clone)]
pub struct BridgeManager {
    config_store: ConfigStore,
    config: Arc<RwLock<BridgeConfig>>,
    client: WorkBuddyClient,
    metrics: Arc<BridgeMetrics>,
    server: ServerHandle,
}

impl BridgeManager {
    /// Initializes the manager using the default config store (`~/.config/loopbuddy`).
    pub fn init_default() -> Result<Self> {
        let store = ConfigStore::default_store()?;
        Self::init_with_store(store)
    }

    /// Initializes the manager with a custom `ConfigStore` (useful for tests).
    pub fn init_with_store(config_store: ConfigStore) -> Result<Self> {
        Self::init_for_run(config_store, None, None)
    }

    /// Overrides apply only to this manager, never to the stored configuration.
    pub fn init_for_run(
        config_store: ConfigStore,
        port: Option<u16>,
        variant: Option<Variant>,
    ) -> Result<Self> {
        Self::init_with_upstream(config_store, port, variant, None)
    }

    /// Serve only this local model endpoint for the lifetime of this manager.
    pub fn init_for_local_model(
        store: ConfigStore,
        port: Option<u16>,
        model_port: u16,
    ) -> Result<Self> {
        Self::init_with_upstream(store, port, None, Some(model_port))
    }

    fn init_with_upstream(
        config_store: ConfigStore,
        port: Option<u16>,
        variant: Option<Variant>,
        model_port: Option<u16>,
    ) -> Result<Self> {
        let mut cfg = config_store.load_or_init()?;
        if let Some(port) = port {
            cfg.port = port;
        }
        if let Some(variant) = variant {
            cfg.variant = variant;
        }
        cfg.validate()?;
        let local_model = model_port
            .map(|port| local_model::LocalModel::new(port, cfg.port))
            .transpose()?;
        let config = Arc::new(RwLock::new(cfg));
        let auth_store = AuthStore::new(config_store.clone());
        let client = WorkBuddyClient::new(auth_store)?;
        let metrics = Arc::new(BridgeMetrics::default());
        let state = AppState {
            local_model,
            config: Arc::clone(&config),
            client: client.clone(),
            metrics: Arc::clone(&metrics),
            store: config_store.clone(),
        };
        let server = ServerHandle::new(state);
        Ok(Self {
            config_store,
            config,
            client,
            metrics,
            server,
        })
    }

    pub fn client(&self) -> &WorkBuddyClient {
        &self.client
    }

    pub fn server(&self) -> &ServerHandle {
        &self.server
    }

    pub async fn config(&self) -> BridgeConfig {
        self.config.read().await.clone()
    }

    pub async fn start_server(&self) -> Result<u16> {
        self.server.start().await
    }

    pub async fn stop_server(&self) -> Result<()> {
        self.server.stop().await
    }

    pub async fn set_running(&self, enabled: bool) -> Result<bool> {
        if enabled {
            self.server.start().await?;
            Ok(true)
        } else {
            self.server.stop().await?;
            Ok(false)
        }
    }

    pub fn store(&self) -> &ConfigStore {
        &self.config_store
    }

    async fn change_config(&self, edit: impl FnOnce(&mut BridgeConfig)) -> Result<BridgeConfig> {
        let mut guard = self.config.write().await;
        let mut updated = guard.clone();
        edit(&mut updated);
        self.config_store.save_if_current(&guard, &updated)?;
        *guard = updated.clone();
        Ok(updated)
    }

    pub async fn set_variant(&self, variant: Variant) -> Result<BridgeConfig> {
        self.change_config(|cfg| cfg.variant = variant).await
    }

    pub async fn set_preferences(
        &self,
        preferences: Preferences,
        auto_start: bool,
    ) -> Result<BridgeConfig> {
        self.change_config(|cfg| {
            cfg.preferences = preferences;
            cfg.auto_start = auto_start;
        })
        .await
    }

    pub async fn set_port(&self, port: u16) -> Result<BridgeConfig> {
        self.server.change_port(port).await
    }

    pub async fn rotate_api_key(&self) -> Result<BridgeConfig> {
        self.change_config(|cfg| cfg.api_key = generate_api_key())
            .await
    }

    pub async fn fetch_models(&self) -> Result<Vec<ModelInfo>> {
        if self.server.app_state().local_model.is_some() {
            return Err(error::BridgeError::Config(
                "WorkBuddy is disabled in local model mode".into(),
            ));
        }
        let variant = self.config.read().await.variant;
        self.client.fetch_models(variant).await
    }

    pub async fn fetch_credits(&self) -> Result<CreditsInfo> {
        if self.server.app_state().local_model.is_some() {
            return Err(error::BridgeError::Config(
                "WorkBuddy is disabled in local model mode".into(),
            ));
        }
        let variant = self.config.read().await.variant;
        self.client.fetch_credits(variant).await
    }

    pub async fn snapshot(&self) -> BridgeSnapshot {
        let cfg = self.config.read().await.clone();
        let bound = self.server.bound_port().await;
        let running = bound.is_some();
        let port = bound.unwrap_or(cfg.port);
        let (account, account_error) = if self.server.app_state().local_model.is_some() {
            (None, None)
        } else {
            match self.client.account_summary(cfg.variant).await {
                Ok(acc) => (Some(acc), None),
                Err(err) => (None, Some(err.to_string())),
            }
        };

        BridgeSnapshot {
            running,
            variant: cfg.variant,
            port,
            base_url: format!("http://127.0.0.1:{port}/v1"),
            api_key: cfg.api_key,
            auto_start: cfg.auto_start,
            preferences: cfg.preferences,
            usage: self.config_store.usage().ok(),
            metrics: self.metrics.snapshot(),
            account,
            account_error,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use http_body_util::BodyExt;
    use serde_json::json;
    use tower::ServiceExt;

    #[test]
    fn normalize_rewrites_developer_and_forces_stream() {
        let raw = json!({
            "model": "deepseek-v3",
            "stream": false,
            "reasoning_effort": "off",
            "tool_choice": { "type": "function", "function": { "name": "read_file" } },
            "messages": [
                { "role": "developer", "content": "You are OpenClaw." },
                { "role": "user", "content": "Hello OpenClaw" }
            ]
        });
        let out = normalize::prepare_chat_body(raw, false);
        assert_eq!(out["stream"], json!(true));
        assert!(out.get("reasoning_effort").is_none());
        assert_eq!(out["tool_choice"], json!("read_file"));
        assert_eq!(out["messages"][0]["role"], json!("system"));
        assert_eq!(out["messages"][0]["content"], json!("You are OpenClaw."));
        // User message is preserved verbatim
        assert_eq!(out["messages"][1]["content"], json!("Hello OpenClaw"));
    }

    #[test]
    fn sse_aggregator_combines_content_reasoning_and_tool_calls() {
        let mut agg = sse::SseAggregator::new(Some("fallback-model".into()));
        let chunks = concat!(
            "data: {\"id\":\"cmpl-1\",\"model\":\"glm-5\",\"created\":1700000000,\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"reasoning_content\":\"think \"}}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hello \"}}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"world!\",\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"get_time\",\"arguments\":\"{\\\"tz\\\":\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"UTC\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5,\"total_tokens\":15}}\n\n",
            "data: [DONE]\n\n"
        );
        agg.push_bytes(chunks.as_bytes()).unwrap();
        let res = agg.finish().unwrap();
        assert_eq!(res["id"], json!("cmpl-1"));
        assert_eq!(res["model"], json!("glm-5"));
        assert_eq!(
            res["choices"][0]["message"]["content"],
            json!("Hello world!")
        );
        assert_eq!(
            res["choices"][0]["message"]["reasoning_content"],
            json!("think ")
        );
        assert_eq!(res["choices"][0]["finish_reason"], json!("tool_calls"));
        assert_eq!(
            res["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"],
            json!("{\"tz\":\"UTC\"}")
        );
        assert_eq!(res["usage"]["total_tokens"], json!(15));
    }

    #[tokio::test]
    async fn router_enforces_bearer_auth_and_loopback_host() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = BridgeManager::init_with_store(ConfigStore::with_dir(dir.path())).unwrap();
        let router = server::build_router(mgr.server().app_state().clone());

        // /health works on localhost
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .header("host", "127.0.0.1:18765")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // Non-loopback Host is rejected (DNS rebinding guard)
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .header("host", "evil.example.com")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // /v1/models without Bearer token is 401
        let resp = router
            .oneshot(
                Request::builder()
                    .uri("/v1/models")
                    .header("host", "127.0.0.1:18765")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let json_err: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json_err["error"]["code"], json!("invalid_api_key"));
    }
}
