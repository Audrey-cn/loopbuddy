//! Optional per-process OpenAI-compatible inference on a fixed IPv4 loopback port.
use crate::error::{BridgeError, Result};
use reqwest::{Client, Response, redirect::Policy};
use serde_json::Value;
use std::time::Duration;

#[derive(Clone)]
pub(crate) struct LocalModel {
    pub port: u16,
    http: Client,
}

impl LocalModel {
    pub fn new(port: u16, listen: u16) -> Result<Self> {
        if port < 1024 || port == listen {
            return Err(BridgeError::Config(
                "local model port must be >= 1024 and different from the listen port".into(),
            ));
        }
        let http = Client::builder()
            .no_proxy()
            .redirect(Policy::none())
            .connect_timeout(Duration::from_secs(5))
            .build()?;
        Ok(Self { port, http })
    }

    fn checked(response: Response) -> Result<Response> {
        let status = response.status();
        if !status.is_success() {
            return Err(BridgeError::Upstream {
                status: if status.is_client_error() || status.is_server_error() {
                    status.as_u16()
                } else {
                    502
                },
                message: "local model rejected request".into(),
            });
        }
        Ok(response)
    }

    pub async fn models(&self) -> Result<Value> {
        let url = format!("http://127.0.0.1:{}/v1/models", self.port);
        let mut response = Self::checked(self.http.get(url).send().await?)?;
        let invalid = || BridgeError::Upstream {
            status: 502,
            message: "invalid local model directory".into(),
        };
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            if body.len() + chunk.len() > 2 * 1024 * 1024 {
                return Err(invalid());
            }
            body.extend_from_slice(&chunk);
        }
        let catalog: Value = serde_json::from_slice(&body).map_err(|_| invalid())?;
        let entries = catalog["data"].as_array().ok_or_else(invalid)?;
        if entries
            .iter()
            .any(|entry| entry["id"].as_str().is_none_or(|id| id.trim().is_empty()))
        {
            return Err(invalid());
        }
        Ok(catalog)
    }

    pub async fn chat_stream(&self, mut payload: Value) -> Result<Response> {
        let url = format!("http://127.0.0.1:{}/v1/chat/completions", self.port);
        payload["stream"] = Value::Bool(true);
        Self::checked(self.http.post(url).json(&payload).send().await?)
    }
}
