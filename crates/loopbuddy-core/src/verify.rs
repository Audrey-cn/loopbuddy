use crate::{BridgeManager, config::Variant, server::build_router};
use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio::{sync::RwLock, time::timeout};
use tower::ServiceExt;

impl BridgeManager {
    /// Run one metered chat through the bridge after the user confirms the model and region.
    pub async fn verify_model(&self, model: String, variant: Variant) -> Result<(), &'static str> {
        const FAILED: &str = "验证失败，请检查模型可用性和网络连接。";
        if model.trim().is_empty() {
            return Err("请选择要验证的模型。");
        }
        timeout(Duration::from_secs(20), async {
            let config = self.config().await;
            if config.variant != variant {
                return Err("地区已切换，请刷新模型列表后重新确认。");
            }
            if self.server.bound_port().await != Some(config.port) {
                return Err("请确认本地服务已启动，再重新验证。");
            }
            let payload = json!({
                "model": model,
                "messages": [{"role": "user", "content": "Reply OK."}],
                "max_tokens": 8,
                "stream": false
            });
            let request = Request::post("/v1/chat/completions")
                .header(header::HOST, "127.0.0.1")
                .header(header::AUTHORIZATION, format!("Bearer {}", config.api_key))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(payload.to_string()))
                .map_err(|_| FAILED)?;

            // Keep the confirmed region stable across the router's separate auth and chat reads.
            let mut state = self.server.app_state().clone();
            state.config = Arc::new(RwLock::new(config));
            let response = build_router(state)
                .oneshot(request)
                .await
                .map_err(|_| FAILED)?;
            match response.status() {
                StatusCode::OK => {}
                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                    return Err("请检查当前地区的登录状态和模型权限。");
                }
                StatusCode::TOO_MANY_REQUESTS => return Err("请求受限，请检查额度并稍后重试。"),
                _ => return Err(FAILED),
            }
            let bytes = to_bytes(response.into_body(), 64 * 1024)
                .await
                .map_err(|_| FAILED)?;
            let answer: Value = serde_json::from_slice(&bytes).map_err(|_| FAILED)?;
            if answer["choices"][0]["message"]["content"]
                .as_str()
                .is_none_or(|content| content.trim().is_empty())
            {
                return Err("模型未返回文字，请检查模型设置或换用其他模型。");
            }
            Ok(())
        })
        .await
        .map_err(|_| "验证超时，请检查网络连接后重试。")?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ConfigStore;
    use axum::{Json, Router, routing::post};
    use tokio::{net::TcpListener, sync::mpsc};

    #[tokio::test]
    async fn verification_uses_one_metered_chat_and_rejects_empty_answers() {
        let dir = tempfile::tempdir().unwrap();
        let store = ConfigStore::with_dir(dir.path());
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bridge = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let manager = BridgeManager::init_for_local_model(
            store.clone(),
            Some(bridge.local_addr().unwrap().port()),
            upstream.local_addr().unwrap().port(),
        )
        .unwrap();
        let (tx, mut requests) = mpsc::unbounded_channel();
        let mock = Router::new().route("/v1/chat/completions", post(move |Json(body): Json<Value>| {
            let tx = tx.clone();
            async move {
                let content = if body["model"] == "empty" { "  " } else { "OK" };
                tx.send(body).unwrap();
                format!("data: {}\n\ndata: [DONE]\n\n", json!({
                    "choices": [{"index": 0, "delta": {"content": content}, "finish_reason": "stop"}],
                    "usage": {"total_tokens": 4}
                }))
            }
        }));
        let task = tokio::spawn(async move { axum::serve(upstream, mock).await.unwrap() });
        assert!(
            manager
                .verify_model("test".into(), Variant::Cn)
                .await
                .is_err()
        );
        drop(bridge);
        manager.start_server().await.unwrap();
        assert!(
            manager
                .verify_model("test".into(), Variant::Global)
                .await
                .is_err()
        );
        assert!(manager.verify_model(" ".into(), Variant::Cn).await.is_err());
        assert_eq!(manager.metrics.snapshot().chat_requests, 0);
        assert!(requests.is_empty());
        manager
            .metrics
            .set_catalog(std::iter::once("test".to_owned()));
        manager
            .verify_model("test".into(), Variant::Cn)
            .await
            .unwrap();
        assert!(
            manager
                .verify_model("empty".into(), Variant::Cn)
                .await
                .is_err()
        );
        assert_eq!(manager.metrics.recent_models(), ["test"]);
        manager.metrics.set_catalog(std::iter::empty());
        assert!(manager.metrics.recent_models().is_empty());
        for model in ["test", "empty"] {
            assert_eq!(
                requests.try_recv().unwrap(),
                json!({
                    "model": model,
                    "messages": [{"role": "user", "content": "Reply OK."}],
                    "max_tokens": 8,
                    "stream": true
                })
            );
        }
        assert!(requests.is_empty());
        assert_eq!(manager.metrics.snapshot().chat_requests, 2);
        manager.stop_server().await.unwrap();
        task.abort();
        let usage = timeout(Duration::from_secs(2), async {
            loop {
                let usage = store.usage().unwrap();
                if usage.requests == 2 {
                    break usage;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!((usage.completed, usage.known_tokens), (2, 8));
    }
}
