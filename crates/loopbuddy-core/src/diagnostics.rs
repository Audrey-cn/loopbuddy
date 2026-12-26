//! Local-only probes. Do not forward API keys, follow redirects or initiate inference.
use crate::{BridgeManager, config::Variant, server::MetricsSnapshot};
use serde::{Deserialize, Serialize};
use std::time::Duration;

#[derive(Deserialize)]
struct Health {
    ok: bool,
    service: String,
    version: String,
}

#[derive(Deserialize)]
pub struct LiveStatus {
    ok: bool,
    pub variant: Variant,
    pub port: u16,
    pub local_model_port: Option<u16>,
    pub metrics: MetricsSnapshot,
}

pub enum Probe {
    Online(LiveStatus, String),
    Offline,
    Occupied,
    Unknown,
}

impl Probe {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Online(..) => "online",
            Self::Offline => "offline",
            Self::Occupied => "occupied",
            Self::Unknown => "unknown",
        }
    }
}

/// Probe only the explicitly selected port. An unrelated listener must not be called LoopBuddy.
pub async fn probe(port: u16) -> Probe {
    async fn get<T: serde::de::DeserializeOwned>(
        client: &reqwest::Client,
        url: String,
    ) -> std::result::Result<T, Probe> {
        let mut response = client.get(url).send().await.map_err(|err| {
            if err.is_connect() && !err.is_timeout() {
                Probe::Offline
            } else {
                Probe::Unknown
            }
        })?;
        if !response.status().is_success() {
            return Err(Probe::Occupied);
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| Probe::Unknown)? {
            if body.len() + chunk.len() > 16384 {
                return Err(Probe::Occupied);
            }
            body.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&body).map_err(|_| Probe::Occupied)
    }
    // A closed IPv4 loopback port can take longer than 1.2s to return
    // WSAECONNREFUSED on Windows. A timeout alone remains inconclusive.
    let deadline = if cfg!(windows) {
        Duration::from_secs(4)
    } else {
        Duration::from_millis(1200)
    };
    let Ok(client) = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(deadline)
        .build()
    else {
        return Probe::Unknown;
    };
    let addr = format!("http://127.0.0.1:{port}");
    let health = match get::<Health>(&client, format!("{addr}/health")).await {
        Ok(h) if h.ok && h.service == "loopbuddy" => h,
        Ok(_) => return Probe::Occupied,
        Err(status) => return status,
    };
    match get::<LiveStatus>(&client, format!("{addr}/status")).await {
        Ok(status) if status.ok && status.port == port => Probe::Online(status, health.version),
        _ => Probe::Unknown,
    }
}

#[derive(Serialize)]
pub struct Check {
    pub id: &'static str,
    pub label: &'static str,
    pub status: &'static str,
    pub detail: String,
    pub action: Option<&'static str>,
}

#[derive(Serialize)]
pub struct Report {
    pub ok: bool,
    pub checks: Vec<Check>,
}

impl Report {
    pub fn initialization_failed() -> Self {
        Self {
            ok: false,
            checks: vec![Check {
                id: "config",
                label: "本机配置",
                status: "error",
                detail: "无法初始化本机服务".into(),
                action: Some("检查配置目录权限和 config.json 格式，修复后重新启动 LoopBuddy。"),
            }],
        }
    }
}

impl BridgeManager {
    pub async fn doctor(&self, port: Option<u16>) -> Report {
        let cfg = self.config().await;
        let port = port.unwrap_or(cfg.port);
        let mut checks = vec![];
        let mut add = |id, label, status, detail, action| {
            checks.push(Check {
                id,
                label,
                status,
                detail,
                action,
            })
        };
        let (variant, local_port) = match probe(port).await {
            Probe::Online(live, version) => {
                add(
                    "server",
                    "本机服务",
                    "ok",
                    format!("端口 {port} · v{version}"),
                    None,
                );
                (live.variant, live.local_model_port)
            }
            other => {
                let (status, detail, action) = match other {
                    Probe::Offline => (
                        "warn",
                        "未启动",
                        "需要 API 时打开服务开关，或核对指定的端口",
                    ),
                    Probe::Occupied => ("error", "端口由其他程序占用", "选择空闲端口再启动服务"),
                    _ => ("warn", "未能确认服务状态", "检查端口及运行中的进程后重试"),
                };
                add(
                    "server",
                    "本机服务",
                    status,
                    format!("{port} · {detail}"),
                    Some(action),
                );
                (cfg.variant, None)
            }
        };
        if let Some(port) = local_port {
            add(
                "local_model",
                "本机模型",
                "unknown",
                format!("已指定 127.0.0.1:{port}，未探测模型服务"),
                None,
            );
        } else {
            match self.client().account_summary(variant).await {
                Ok(a) if !a.is_expired => add(
                    "account",
                    "本机账号",
                    "ok",
                    format!("{} · 本地记录有效", variant),
                    None,
                ),
                Ok(_) => add(
                    "account",
                    "本机账号",
                    "warn",
                    "本地记录已过期".into(),
                    Some("请在对应版本的 WorkBuddy 中确认登录状态"),
                ),
                Err(_) => add(
                    "account",
                    "本机账号",
                    "error",
                    "未能读取本机账号状态".into(),
                    Some("打开对应版本的 WorkBuddy 并确认已登录"),
                ),
            }
        }
        let mut history = String::from("未调用模型。");
        match self.store().usage() {
            Ok(day) => {
                if day.incomplete {
                    add(
                        "usage",
                        "本机统计",
                        "warn",
                        "今日统计不完整".into(),
                        Some("检查配置目录可写性和磁盘空间。已保存的用量可在今日统计中查看。"),
                    );
                }
                // History is per configuration directory, never proof of the current account.
                for (label, at) in [("成功", day.last_success_at), ("失败", day.last_error_at)]
                {
                    if let Some(at) = at.and_then(|v| chrono::DateTime::parse_from_rfc3339(&v).ok())
                    {
                        history.push_str(&format!(" 今日最近{label} {}。", at.format("%H:%M:%S")));
                    }
                }
            }
            Err(_) => add(
                "usage",
                "本机统计",
                "warn",
                "无法读取今日用量".into(),
                Some("检查配置目录是否可读及 usage.json 格式"),
            ),
        }
        add(
            "chat",
            "当前对话能力",
            "unknown",
            history,
            if local_port.is_some() {
                Some("从客户端向本机模型发起一次对话进行验证。")
            } else {
                Some("历史涵盖本机各地区和账号。需要实测时请从客户端发起一次对话，可能消耗积分。")
            },
        );
        Report {
            ok: checks.iter().all(|c| matches!(c.status, "ok" | "unknown")),
            checks,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn a_closed_loopback_port_reports_offline() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let status = probe(port).await;
        assert!(matches!(status, Probe::Offline), "got {}", status.label());
    }

    #[tokio::test]
    async fn foreign_http_service_is_not_a_live_bridge() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let unrelated = axum::Router::new().route(
            "/health",
            axum::routing::get(|| async {
                axum::Json(serde_json::json!({"service":"other","ok":true,"version":"1"}))
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, unrelated).await.unwrap() });
        assert!(matches!(probe(port).await, Probe::Occupied));
        server.abort();
    }
}
