use chrono::{DateTime, Duration as ChronoDuration, Local, NaiveDateTime, Timelike, Utc};
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue, ORIGIN, REFERER, USER_AGENT};
use reqwest::{Client, Response, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tracing::{debug, warn};
use uuid::Uuid;

use crate::auth::{AccountSummary, AuthStore, Credential, now_unix_ms};
use crate::config::Variant;
use crate::error::{BridgeError, Result};
use crate::identity::{CLI_USER_AGENT, ClientIdentity};
use crate::normalize::{is_channel_gate_error, prepare_chat_body};

const CN_CHAT_BASE: &str = "https://copilot.tencent.com";
const CN_BILLING_BASE: &str = "https://www.codebuddy.cn";
const CN_WEB_BASE: &str = "https://www.workbuddy.cn";
const GLOBAL_BASE: &str = "https://www.workbuddy.ai";

const CHANNEL_GATE_RETRY_DELAYS_MS: &[u64] = &[400, 1200];
const USER_RESOURCE_WINDOW_MS: i64 = 3_185_136_000_000;

/// Normalized model entry returned by `/v1/models` and the UI model picker.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ModelInfo {
    pub id: String,
    pub name: String,
    pub vendor: Option<String>,
    pub max_input_tokens: Option<u64>,
    pub max_output_tokens: Option<u64>,
    pub description: Option<String>,
    /// Base credit multiplier from upstream `credits` (e.g. `x0.29` -> `0.29`).
    pub rate: Option<f64>,
    /// Multiplier after any currently active promotion discount.
    pub effective_rate: Option<f64>,
    /// `true` when a promotion discount is in effect right now.
    pub discount_active: bool,
    pub badges: Vec<ModelBadge>,
    pub is_free: bool,
}

/// Promotion / tier badge attached to a model (e.g. 夜间折扣, 限时免费, 订阅优先).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ModelBadge {
    pub label: String,
    pub color: Option<String>,
    pub text: Option<String>,
    /// `true` when the promotion window is currently open.
    pub active: bool,
}

#[derive(Debug, Clone, PartialEq)]
struct Promo {
    label: String,
    color: Option<String>,
    text: Option<String>,
    priority: i64,
    /// Whether the badge should be rendered at all (hidden when expired / activeOnly & inactive).
    visible: bool,
    active: bool,
    discounted_rate: Option<f64>,
}

/// Account credit / quota snapshot returned by WorkBuddy's billing API.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CreditsInfo {
    pub mode: String,
    pub remaining: Option<f64>,
    pub total: Option<f64>,
    pub used: Option<f64>,
    pub unlimited: bool,
    pub reset_time: Option<String>,
    pub unit: String,
    pub packages: Vec<CreditPackage>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CreditPackage {
    pub name: String,
    pub remaining: f64,
    pub total: f64,
    pub expires_at: Option<String>,
}

/// Upstream HTTP client wrapping WorkBuddy CN & Global endpoints with single-flight token refresh.
#[derive(Clone)]
pub struct WorkBuddyClient {
    http: Client,
    auth_store: AuthStore,
    refresh_lock: Arc<Mutex<()>>,
}

impl WorkBuddyClient {
    pub fn new(auth_store: AuthStore) -> Result<Self> {
        let http = Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .pool_idle_timeout(Duration::from_secs(60))
            .build()?;
        Ok(Self {
            http,
            auth_store,
            refresh_lock: Arc::new(Mutex::new(())),
        })
    }

    pub fn auth_store(&self) -> &AuthStore {
        &self.auth_store
    }

    /// Loads the current account summary without exposing any secrets.
    pub async fn account_summary(&self, variant: Variant) -> Result<AccountSummary> {
        let (cred, source) = self.auth_store.load_effective(variant).await?;
        Ok(cred.summary(variant, source))
    }

    /// Returns a fresh credential, refreshing proactively if within the 5-minute expiry window.
    pub async fn get_valid_credential(&self, variant: Variant) -> Result<Credential> {
        let (cred, _) = self.auth_store.load_effective(variant).await?;
        if cred.needs_refresh(now_unix_ms()) && cred.refresh_token.is_some() {
            match self.refresh_credential(variant, &cred).await {
                Ok(refreshed) => return Ok(refreshed),
                Err(err) => {
                    warn!("proactive WorkBuddy token refresh failed; using existing token: {err}");
                }
            }
        }
        Ok(cred)
    }

    /// Single-flight token refresh via `POST <chat_base>/v2/plugin/auth/token/refresh`.
    /// Persists the refreshed token strictly to the bridge-owned `0600` cache file.
    pub async fn refresh_credential(
        &self,
        variant: Variant,
        stale: &Credential,
    ) -> Result<Credential> {
        let _guard = self.refresh_lock.lock().await;

        // Re-check cache in case another concurrent request already refreshed this token.
        if let Ok((latest, _)) = self.auth_store.load_effective(variant).await
            && latest.access_token != stale.access_token
            && !latest.needs_refresh(now_unix_ms())
        {
            return Ok(latest);
        }

        let refresh_token = stale.refresh_token.as_deref().ok_or_else(|| {
            BridgeError::AuthInvalid(
                "WorkBuddy token expired and no refreshToken is available; please sign in again in WorkBuddy"
                    .to_string(),
            )
        })?;

        let is_global = stale.is_global_region(variant);
        let url = format!("{}/v2/plugin/auth/token/refresh", chat_base(is_global));
        let mut headers = common_headers(is_global, CLI_USER_AGENT)?;
        headers.insert(
            HeaderName::from_static("x-refresh-token"),
            header_val(refresh_token)?,
        );
        headers.insert(
            HeaderName::from_static("x-auth-refresh-source"),
            HeaderValue::from_static("workbuddy"),
        );
        if let Some(eid) = stale.enterprise_id.as_deref() {
            headers.insert(
                HeaderName::from_static("x-enterprise-id"),
                header_val(eid)?,
            );
        }

        let resp = self.http.post(&url).headers(headers).send().await?;
        let status = resp.status();
        let body_text = resp.text().await.unwrap_or_default();

        if !status.is_success() {
            return Err(BridgeError::Upstream {
                status: status.as_u16(),
                message: format!("token refresh failed: {}", truncate_msg(&body_text)),
            });
        }

        let json_body: Value = serde_json::from_str(&body_text).map_err(|err| {
            BridgeError::Upstream {
                status: status.as_u16(),
                message: format!("invalid token refresh JSON: {err}"),
            }
        })?;

        if let Some(code) = json_body.get("code").and_then(Value::as_i64)
            && code != 0
        {
            let msg = json_body
                .get("msg")
                .or_else(|| json_body.get("message"))
                .and_then(Value::as_str)
                .unwrap_or("unknown refresh error");
            return Err(BridgeError::Upstream {
                status: 401,
                message: format!("token refresh rejected (code {code}): {msg}"),
            });
        }

        let data = json_body.get("data").unwrap_or(&json_body);
        let new_access = data
            .get("accessToken")
            .or_else(|| data.get("access_token"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                BridgeError::Upstream {
                    status: 502,
                    message: "token refresh response missing accessToken".into(),
                }
            })?
            .to_string();

        let new_refresh = data
            .get("refreshToken")
            .or_else(|| data.get("refresh_token"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| stale.refresh_token.clone());

        let expires_in_secs = data
            .get("expiresIn")
            .or_else(|| data.get("expires_in"))
            .and_then(Value::as_i64)
            .unwrap_or(7200);
        let new_expires_at_ms = now_unix_ms().saturating_add(expires_in_secs.saturating_mul(1000));

        let new_domain = data
            .get("domain")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| stale.domain.clone());

        let updated = Credential {
            access_token: new_access,
            refresh_token: new_refresh,
            expires_at_ms: new_expires_at_ms,
            refresh_expires_at_ms: stale.refresh_expires_at_ms,
            domain: new_domain,
            uid: stale.uid.clone(),
            enterprise_id: stale.enterprise_id.clone(),
            nickname: stale.nickname.clone(),
        };

        self.auth_store.save_refreshed_cache(variant, &updated)?;
        debug!("refreshed WorkBuddy ({variant}) access token into bridge-owned cache");
        Ok(updated)
    }

    /// Sends a normalized chat completion request to WorkBuddy (`POST /v2/chat/completions`),
    /// automatically handling one 401 token refresh and up to 2 transient channel-gate retries.
    pub async fn chat_stream(&self, variant: Variant, raw_body: Value) -> Result<Response> {
        let mut cred = self.get_valid_credential(variant).await?;
        let mut refreshed_on_401 = false;
        let mut gate_attempt = 0usize;

        loop {
            let is_global = cred.is_global_region(variant);
            let identity = ClientIdentity::detect(variant);
            let url = format!("{}/v2/chat/completions", chat_base(is_global));
            let headers = build_chat_headers(&cred, is_global, &identity)?;
            let body = prepare_chat_body(raw_body.clone(), is_global);

            let resp = self.http.post(&url).headers(headers).json(&body).send().await?;
            let status = resp.status();

            if status.is_success() {
                return Ok(resp);
            }

            let err_text = resp.text().await.unwrap_or_default();

            if status == StatusCode::UNAUTHORIZED && !refreshed_on_401 && cred.refresh_token.is_some()
            {
                refreshed_on_401 = true;
                cred = self.refresh_credential(variant, &cred).await?;
                continue;
            }

            if is_channel_gate_error(&err_text) && gate_attempt < CHANNEL_GATE_RETRY_DELAYS_MS.len()
            {
                let delay = CHANNEL_GATE_RETRY_DELAYS_MS[gate_attempt];
                gate_attempt += 1;
                warn!("WorkBuddy channel-gate hit; retrying in {delay}ms (attempt {gate_attempt})");
                tokio::time::sleep(Duration::from_millis(delay)).await;
                continue;
            }

            return Err(BridgeError::Upstream {
                status: status.as_u16(),
                message: truncate_msg(&err_text),
            });
        }
    }

    /// Fetches the user's available models from `GET <chat_base>/v3/config` (and merges best-effort
    /// promotion badges from `GET /console/enterprises/personal/models` on CN).
    pub async fn fetch_models(&self, variant: Variant) -> Result<Vec<ModelInfo>> {
        let mut cred = self.get_valid_credential(variant).await?;
        let mut refreshed = false;

        let config_json = loop {
            let is_global = cred.is_global_region(variant);
            let identity = ClientIdentity::detect(variant);
            let url = format!("{}/v3/config", chat_base(is_global));
            // CN: use the desktop User-Agent — the CodeBuddy CLI UA returns a trimmed config
            // without the 快速/均衡/极致 tiers, `modelPromotions` and `modelTiers`.
            let user_agent = if is_global {
                identity.config_user_agent(true)
            } else {
                identity.chat_user_agent()
            };
            let mut headers = common_headers(is_global, &user_agent)?;
            apply_auth_headers(&mut headers, &cred)?;

            let resp = self.http.get(&url).headers(headers).send().await?;
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();

            if status == StatusCode::UNAUTHORIZED && !refreshed && cred.refresh_token.is_some() {
                refreshed = true;
                cred = self.refresh_credential(variant, &cred).await?;
                continue;
            }
            if !status.is_success() {
                return Err(BridgeError::Upstream {
                    status: status.as_u16(),
                    message: format!("failed to fetch /v3/config: {}", truncate_msg(&text)),
                });
            }
            break serde_json::from_str::<Value>(&text).map_err(|err| BridgeError::Upstream {
                status: 502,
                message: format!("invalid /v3/config JSON: {err}"),
            })?;
        };

        Ok(parse_models_from_v3_config(&config_json))
    }

    /// Fetches the user's remaining credits/quota from WorkBuddy's billing API.
    pub async fn fetch_credits(&self, variant: Variant) -> Result<CreditsInfo> {
        let mut cred = self.get_valid_credential(variant).await?;
        let mut refreshed = false;

        loop {
            let is_global = cred.is_global_region(variant);
            let is_cn_enterprise = !is_global
                && cred
                    .enterprise_id
                    .as_deref()
                    .is_some_and(|e| !e.trim().is_empty());

            // CN personal accounts on WorkBuddy Desktop 5.x use `/billing/meter/get-user-resource-summary`
            // on `https://www.workbuddy.cn` (the legacy `/v2/billing/meter/get-user-resource` on
            // `www.codebuddy.cn` now rejects with HTTP 403 / code 10085). Fall back to the legacy
            // endpoint if the summary endpoint returns an error.
            if !is_global && !is_cn_enterprise {
                let url = format!("{CN_WEB_BASE}/billing/meter/get-user-resource-summary");
                let mut headers = build_billing_headers(&cred)?;
                headers.insert(
                    HeaderName::from_static("accept-language"),
                    HeaderValue::from_static("zh"),
                );
                headers.insert(
                    HeaderName::from_static("x-request-id"),
                    header_val(&Uuid::new_v4().simple().to_string())?,
                );
                headers.insert(
                    HeaderName::from_static("x-product"),
                    HeaderValue::from_static("SaaS"),
                );
                let identity = ClientIdentity::detect(variant);
                headers.insert(USER_AGENT, header_val(&identity.chat_user_agent())?);

                let resp = self.http.post(&url).headers(headers).json(&json!({})).send().await?;
                let status = resp.status();
                let text = resp.text().await.unwrap_or_default();

                if status == StatusCode::UNAUTHORIZED && !refreshed && cred.refresh_token.is_some() {
                    refreshed = true;
                    cred = self.refresh_credential(variant, &cred).await?;
                    continue;
                }

                if status.is_success()
                    && let Ok(parsed) = serde_json::from_str::<Value>(&text)
                    && let Some(credits) = parse_personal_summary_credits(&parsed)
                {
                    return Ok(credits);
                }
                warn!(
                    "CN personal credit summary request failed (status={}): {}; falling back to legacy endpoint",
                    status,
                    truncate_msg(&text)
                );
            }

            let (url, payload) = if is_cn_enterprise {
                (
                    format!("{CN_WEB_BASE}/v2/billing/meter/get-enterprise-user-usage"),
                    json!({}),
                )
            } else {
                let now = Local::now();
                let begin = now.format("%Y-%m-%d %H:%M:%S").to_string();
                let end = (now + ChronoDuration::milliseconds(USER_RESOURCE_WINDOW_MS))
                    .format("%Y-%m-%d %H:%M:%S")
                    .to_string();
                (
                    format!("{}/v2/billing/meter/get-user-resource", billing_base(is_global)),
                    json!({
                        "PageNumber": 1,
                        "PageSize": 100,
                        "ProductCode": "p_tcaca",
                        "Status": [0, 3],
                        "PackageEndTimeRangeBegin": begin,
                        "PackageEndTimeRangeEnd": end,
                    }),
                )
            };

            let headers = build_billing_headers(&cred)?;
            let resp = self.http.post(&url).headers(headers).json(&payload).send().await?;
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();

            if status == StatusCode::UNAUTHORIZED && !refreshed && cred.refresh_token.is_some() {
                refreshed = true;
                cred = self.refresh_credential(variant, &cred).await?;
                continue;
            }
            if !status.is_success() {
                return Err(BridgeError::Upstream {
                    status: status.as_u16(),
                    message: format!("billing request failed: {}", truncate_msg(&text)),
                });
            }

            let parsed: Value = serde_json::from_str(&text).map_err(|err| BridgeError::Upstream {
                status: 502,
                message: format!("invalid billing JSON: {err}"),
            })?;

            return if is_cn_enterprise {
                Ok(parse_enterprise_credits(&parsed))
            } else {
                Ok(parse_personal_credits(&parsed))
            };
        }
    }
}

fn chat_base(is_global: bool) -> &'static str {
    if is_global { GLOBAL_BASE } else { CN_CHAT_BASE }
}

fn billing_base(is_global: bool) -> &'static str {
    if is_global {
        GLOBAL_BASE
    } else {
        CN_BILLING_BASE
    }
}

fn origin_referer(is_global: bool) -> &'static str {
    if is_global {
        GLOBAL_BASE
    } else {
        CN_BILLING_BASE
    }
}

fn header_val(value: &str) -> Result<HeaderValue> {
    HeaderValue::from_str(value).map_err(|err| BridgeError::BadRequest(format!("invalid header value: {err}")))
}

fn common_headers(is_global: bool, user_agent: &str) -> Result<HeaderMap> {
    let origin = origin_referer(is_global);
    let mut headers = HeaderMap::new();
    headers.insert(
        reqwest::header::ACCEPT,
        HeaderValue::from_static("application/json, text/plain, */*"),
    );
    headers.insert(
        HeaderName::from_static("x-requested-with"),
        HeaderValue::from_static("XMLHttpRequest"),
    );
    headers.insert(ORIGIN, header_val(origin)?);
    headers.insert(REFERER, header_val(&format!("{origin}/"))?);
    headers.insert(USER_AGENT, header_val(user_agent)?);
    Ok(headers)
}

fn apply_auth_headers(headers: &mut HeaderMap, cred: &Credential) -> Result<()> {
    headers.insert(
        AUTHORIZATION,
        header_val(&format!("Bearer {}", cred.access_token))?,
    );
    if let Some(uid) = cred.uid.as_deref() {
        headers.insert(HeaderName::from_static("x-user-id"), header_val(uid)?);
    } else {
        headers.insert(
            HeaderName::from_static("x-no-user-id"),
            HeaderValue::from_static("1"),
        );
    }
    if let Some(eid) = cred.enterprise_id.as_deref() {
        headers.insert(HeaderName::from_static("x-enterprise-id"), header_val(eid)?);
    } else {
        headers.insert(
            HeaderName::from_static("x-no-enterprise-id"),
            HeaderValue::from_static("1"),
        );
    }
    if let Some(domain) = cred.domain.as_deref() {
        headers.insert(HeaderName::from_static("x-domain"), header_val(domain)?);
    } else {
        headers.insert(
            HeaderName::from_static("x-no-department-info"),
            HeaderValue::from_static("1"),
        );
    }
    Ok(())
}

fn build_chat_headers(
    cred: &Credential,
    is_global: bool,
    identity: &ClientIdentity,
) -> Result<HeaderMap> {
    let mut headers = common_headers(is_global, &identity.chat_user_agent())?;
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    apply_auth_headers(&mut headers, cred)?;
    headers.insert(
        HeaderName::from_static("x-product"),
        HeaderValue::from_static("SaaS"),
    );

    if is_global {
        let trace_id = Uuid::new_v4().simple().to_string();
        let req_id = Uuid::new_v4().to_string();
        let conv_id = Uuid::new_v4().to_string();
        let conv_req_id = Uuid::new_v4().to_string();
        let conv_msg_id = Uuid::new_v4().to_string();
        headers.insert(HeaderName::from_static("x-trace-id"), header_val(&trace_id)?);
        headers.insert(HeaderName::from_static("x-request-id"), header_val(&req_id)?);
        headers.insert(
            HeaderName::from_static("x-conversation-id"),
            header_val(&conv_id)?,
        );
        headers.insert(
            HeaderName::from_static("x-conversation-request-id"),
            header_val(&conv_req_id)?,
        );
        headers.insert(
            HeaderName::from_static("x-conversation-message-id"),
            header_val(&conv_msg_id)?,
        );
    }

    Ok(headers)
}

fn build_billing_headers(cred: &Credential) -> Result<HeaderMap> {
    let mut headers = HeaderMap::new();
    headers.insert(
        AUTHORIZATION,
        header_val(&format!("Bearer {}", cred.access_token))?,
    );
    headers.insert(
        reqwest::header::ACCEPT,
        HeaderValue::from_static("application/json"),
    );
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    if let Some(uid) = cred.uid.as_deref() {
        headers.insert(HeaderName::from_static("x-user-id"), header_val(uid)?);
    }
    if let Some(eid) = cred.enterprise_id.as_deref() {
        headers.insert(HeaderName::from_static("x-enterprise-id"), header_val(eid)?);
        headers.insert(HeaderName::from_static("x-tenant-id"), header_val(eid)?);
    }
    if let Some(domain) = cred.domain.as_deref() {
        headers.insert(HeaderName::from_static("x-domain"), header_val(domain)?);
    }
    Ok(headers)
}

/// Parses WorkBuddy rate strings such as `"x0.29"`, `"0.50x"` or `"0x"` into a multiplier.
fn parse_rate_value(val: Option<&Value>) -> Option<f64> {
    match val? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => {
            let cleaned: String = s
                .trim()
                .chars()
                .filter(|c| c.is_ascii_digit() || *c == '.' || *c == '-')
                .collect();
            cleaned.parse::<f64>().ok()
        }
        _ => None,
    }
}

fn now_in_tz(tz: &str) -> NaiveDateTime {
    if tz.eq_ignore_ascii_case("Asia/Shanghai")
        || tz.eq_ignore_ascii_case("Asia/Chongqing")
        || tz.eq_ignore_ascii_case("PRC")
    {
        (Utc::now() + ChronoDuration::hours(8)).naive_utc()
    } else {
        Local::now().naive_local()
    }
}

fn parse_hhmm(s: &str) -> Option<u32> {
    let (h, m) = s.trim().split_once(':')?;
    Some(h.trim().parse::<u32>().ok()? * 60 + m.trim().parse::<u32>().ok()?)
}

/// Evaluates a promotion `schedule`: returns `(has_date_range, date_ok, window_ok)`.
fn schedule_status(schedule: Option<&Value>) -> (bool, bool, bool) {
    let Some(s) = schedule.filter(|v| v.is_object()) else {
        return (false, true, true);
    };
    let now = Utc::now();
    let has_range = s.get("validFrom").is_some() || s.get("validUntil").is_some();
    let mut date_ok = true;
    if let Some(from) = s.get("validFrom").and_then(Value::as_str)
        && let Ok(dt) = DateTime::parse_from_rfc3339(from)
        && now < dt.with_timezone(&Utc)
    {
        date_ok = false;
    }
    if let Some(until) = s.get("validUntil").and_then(Value::as_str)
        && let Ok(dt) = DateTime::parse_from_rfc3339(until)
        && now >= dt.with_timezone(&Utc)
    {
        date_ok = false;
    }
    if let Some(daily) = s.get("daily").and_then(Value::as_array) {
        let tz = s
            .get("timezone")
            .and_then(Value::as_str)
            .unwrap_or("Asia/Shanghai");
        let local = now_in_tz(tz);
        let mins = local.hour() * 60 + local.minute();
        let inside = daily.iter().any(|w| {
            let (Some(start), Some(end)) = (
                w.get("start").and_then(Value::as_str).and_then(parse_hhmm),
                w.get("end").and_then(Value::as_str).and_then(parse_hhmm),
            ) else {
                return false;
            };
            if start <= end {
                mins >= start && mins < end
            } else {
                mins >= start || mins < end
            }
        });
        if !inside {
            return (has_range, date_ok, false);
        }
    }
    (has_range, date_ok, true)
}

/// Indexes `data.modelPromotions` + `data.modelTiers` by model id.
fn build_promo_index(data: &Value) -> HashMap<String, Vec<Promo>> {
    let mut index: HashMap<String, Vec<Promo>> = HashMap::new();
    for key in ["modelPromotions", "modelTiers"] {
        let Some(items) = data.get(key).and_then(Value::as_array) else {
            continue;
        };
        for item in items {
            if item.get("enabled").and_then(Value::as_bool) == Some(false) {
                continue;
            }
            let Some(ids) = item.get("modelIds").and_then(Value::as_array) else {
                continue;
            };
            let badge = item.get("badge");
            let Some(label) = badge
                .and_then(|b| b.get("label"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let hover = item.get("hover");
            let discount = item.get("discount");
            let (_has_range, date_ok, window_ok) = schedule_status(item.get("schedule"));
            let active = date_ok && window_ok;
            let active_only = badge
                .and_then(|b| b.get("display"))
                .and_then(Value::as_str)
                == Some("activeOnly");
            let promo = Promo {
                label: label.to_string(),
                color: badge
                    .and_then(|b| b.get("color"))
                    .and_then(Value::as_str)
                    .map(str::to_string),
                text: hover
                    .and_then(|h| h.get("textZh").or_else(|| h.get("textEn")))
                    .and_then(Value::as_str)
                    .map(str::to_string),
                priority: item.get("priority").and_then(Value::as_i64).unwrap_or(0),
                visible: if active_only { active } else { date_ok },
                active,
                discounted_rate: parse_rate_value(
                    discount.and_then(|d| d.get("discountedCredits")),
                ),
            };
            for id in ids.iter().filter_map(Value::as_str) {
                index.entry(id.to_string()).or_default().push(promo.clone());
            }
        }
    }
    index
}

/// Parses `/v3/config`, intersecting `agents[name == "cli"].models` with enabled `models[]` entries.
pub fn parse_models_from_v3_config(root: &Value) -> Vec<ModelInfo> {
    let data = root.get("data").filter(|v| v.is_object()).unwrap_or(root);
    let promos = build_promo_index(data);

    let cli_allowed: Option<HashSet<String>> = data
        .get("agents")
        .and_then(Value::as_array)
        .and_then(|agents| {
            agents.iter().find(|a| {
                a.get("name")
                    .and_then(Value::as_str)
                    .is_some_and(|n| n.eq_ignore_ascii_case("cli"))
            })
        })
        .and_then(|cli_agent| cli_agent.get("models"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    item.as_str()
                        .or_else(|| item.get("id").and_then(Value::as_str))
                        .or_else(|| item.get("modelId").and_then(Value::as_str))
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                })
                .collect()
        });

    let Some(raw_models) = data.get("models").and_then(Value::as_array) else {
        return Vec::new();
    };

    let mut seen = HashSet::new();
    let mut result = Vec::new();

    for row in raw_models {
        let Some(id) = row
            .get("id")
            .or_else(|| row.get("modelId"))
            .or_else(|| row.get("model"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };

        if let Some(allowed) = &cli_allowed
            && !allowed.is_empty()
            && !allowed.contains(id)
        {
            continue;
        }

        if let Some(enabled) = row.get("enabled").and_then(Value::as_bool)
            && !enabled
        {
            continue;
        }
        if let Some(disabled) = row.get("disabled").and_then(Value::as_bool)
            && disabled
        {
            continue;
        }

        let max_input = row
            .get("maxInputTokens")
            .or_else(|| row.get("max_input_tokens"))
            .and_then(Value::as_u64);
        let max_output = row
            .get("maxOutputTokens")
            .or_else(|| row.get("max_output_tokens"))
            .and_then(Value::as_u64);

        // WorkBuddy marks disabled / placeholder models with 0 context limits.
        if matches!(max_input, Some(0)) || matches!(max_output, Some(0)) {
            continue;
        }

        if !seen.insert(id.to_string()) {
            continue;
        }

        let name = row
            .get("name")
            .or_else(|| row.get("displayName"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(id)
            .to_string();

        // Upstream `/v3/config` encodes internal single-letter vendor codes (`f`/`e`/`j`)
        // rather than readable provider names; drop single-character codes so `owned_by`
        // falls back cleanly to `"workbuddy"`.
        let vendor = row
            .get("vendor")
            .or_else(|| row.get("provider"))
            .and_then(Value::as_str)
            .map(|s| s.trim().to_string())
            .filter(|s| s.len() > 1);

        let description = row
            .get("descriptionZh")
            .or_else(|| row.get("descriptionEn"))
            .and_then(Value::as_str)
            .map(str::to_string);

        let rate = parse_rate_value(row.get("credits"));
        let mut model_promos = promos.get(id).cloned().unwrap_or_default();
        model_promos.sort_by(|a, b| b.priority.cmp(&a.priority));

        let mut badges: Vec<ModelBadge> = Vec::new();
        let mut effective_rate = rate;
        let mut discount_active = false;
        for promo in &model_promos {
            if !promo.visible {
                continue;
            }
            if badges.iter().any(|b| b.label == promo.label) {
                continue;
            }
            if promo.active
                && let Some(discounted) = promo.discounted_rate
                && !discount_active
            {
                effective_rate = Some(discounted);
                discount_active = true;
            }
            badges.push(ModelBadge {
                label: promo.label.clone(),
                color: promo.color.clone(),
                text: promo.text.clone(),
                active: promo.active,
            });
        }

        let is_free = effective_rate.is_some_and(|r| r <= 0.0);

        result.push(ModelInfo {
            id: id.to_string(),
            name,
            vendor,
            max_input_tokens: max_input,
            max_output_tokens: max_output,
            description,
            rate,
            effective_rate,
            discount_active,
            badges,
            is_free,
        });
    }

    result
}

fn parse_enterprise_credits(root: &Value) -> CreditsInfo {
    let first = root.get("data").unwrap_or(root);
    let data = first
        .get("data")
        .filter(|v| v.is_object())
        .unwrap_or(first);
    let limit = json_f64(data.get("limitNum").or_else(|| data.get("limit_num")));
    let used = json_f64(data.get("credit").or_else(|| data.get("used_num")));
    let reset_time = data
        .get("cycleResetTime")
        .or_else(|| data.get("cycle_reset_time"))
        .and_then(Value::as_str)
        .map(str::to_string);

    let unlimited = matches!(limit, Some(v) if v < 0.0);
    let remaining = match (limit, used, unlimited) {
        (_, _, true) => None,
        (Some(l), Some(u), false) => Some((l - u).max(0.0)),
        (Some(l), None, false) => Some(l.max(0.0)),
        _ => None,
    };

    CreditsInfo {
        mode: "enterprise".to_string(),
        remaining,
        total: if unlimited { None } else { limit },
        used,
        unlimited,
        reset_time,
        unit: "credits".to_string(),
        packages: Vec::new(),
    }
}

/// Parses `POST https://www.workbuddy.cn/billing/meter/get-user-resource-summary`.
fn parse_personal_summary_credits(root: &Value) -> Option<CreditsInfo> {
    let data = root.get("data")?.get("data").filter(|v| v.is_object())
        .or_else(|| root.get("data").filter(|v| v.is_object()))?;
    let packages_arr = data.get("Packages").and_then(Value::as_array)?;
    let sub_code = data
        .get("SubscriptionPackageCode")
        .and_then(Value::as_str)
        .unwrap_or("");
    let sub_name = data
        .get("SubscriptionPackageName")
        .and_then(Value::as_str)
        .unwrap_or("");

    let mut total = 0.0_f64;
    let mut remaining = 0.0_f64;
    let mut packages = Vec::new();

    for pkg in packages_arr {
        let code = pkg
            .get("PackageCode")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let pkg_total = json_f64(
            pkg.get("CycleTotalCapacity")
                .or_else(|| pkg.get("CycleCapacitySizePrecise")),
        )
        .unwrap_or(0.0);
        let pkg_remain = json_f64(
            pkg.get("CycleRemainCapacity")
                .or_else(|| pkg.get("CycleCapacityRemainPrecise")),
        )
        .unwrap_or(0.0);

        total += pkg_total.max(0.0);
        remaining += pkg_remain.max(0.0);

        let name = if !sub_code.is_empty() && code == sub_code && !sub_name.is_empty() {
            sub_name.to_string()
        } else {
            friendly_package_name(code)
        };

        packages.push(CreditPackage {
            name,
            remaining: pkg_remain.max(0.0),
            total: pkg_total.max(0.0),
            expires_at: None,
        });
    }

    let used = (total - remaining).max(0.0);
    Some(CreditsInfo {
        mode: "personal".to_string(),
        remaining: Some(remaining),
        total: Some(total),
        used: Some(used),
        unlimited: false,
        reset_time: None,
        unit: "credits".to_string(),
        packages,
    })
}

fn friendly_package_name(code: &str) -> String {
    let trimmed = code.trim();
    let known = match trimmed {
        "TCACA_code_001_PqouKr6QWV" => Some("Free"),
        "TCACA_code_002_AkiJS3ZHF5" => Some("Pro Monthly"),
        "TCACA_code_003_FAnt7lcmRT" => Some("Pro Yearly"),
        "TCACA_code_005_maRGyrHhw1" => Some("Pro Monthly Plus"),
        "TCACA_code_006_DbXS0lrypC" => Some("Gift"),
        "TCACA_code_007_nzdH5h4Nl0" => Some("Activity"),
        "TCACA_code_008_cfWoLwvjU4" => Some("Free Monthly"),
        "TCACA_code_009_0XmEQc2xOf" => Some("Extra"),
        "TCACA_code_023_4xbGhMrE6q" => Some("Youth"),
        "TCACA_code_026_BaESVICNoi" => Some("Advanced"),
        "TCACA_code_027_0FCGVA6vSa" => Some("Flagship"),
        "TCACA_code_028_NtpWi0jzXs" => Some("Bonus 28"),
        "TCACA_code_029_6wCGEWquYy" => Some("Bonus 29"),
        "TCACA_code_030_BjSt89qTvr" => Some("Bonus 30"),
        "TCACA_code_035_ArVxJcGDsm" => Some("Free Monthly Intl"),
        "TCACA_code_036_lupO5WgNdG" => Some("Extra Intl"),
        "TCACA_code_037_WxOD3MpI2o" => Some("Bonus Intl"),
        "TCACA_code_038_OhvqZtiPKr" => Some("Extra 38"),
        "TCACA_code_039_KRcQj7wUat" => Some("Pro Trial Monthly"),
        "TCACA_code_040_mi9rCYg46x" => Some("Pro Trial Yearly"),
        "TCACA_code_043_6oIkxT7Z0S" => Some("Buddy One VIP"),
        _ => None,
    };
    known.unwrap_or(if trimmed.is_empty() { "Package" } else { trimmed }).to_string()
}

fn parse_personal_credits(root: &Value) -> CreditsInfo {
    let accounts = root
        .pointer("/data/Response/Data/Accounts")
        .or_else(|| root.pointer("/Response/Data/Accounts"))
        .or_else(|| root.pointer("/data/accounts"))
        .and_then(Value::as_array);

    let mut total = 0.0_f64;
    let mut remaining = 0.0_f64;
    let mut packages = Vec::new();
    let mut earliest_expiry: Option<String> = None;

    if let Some(list) = accounts {
        for acc in list {
            let pkg_total = json_f64(
                acc.get("Total")
                    .or_else(|| acc.get("total"))
                    .or_else(|| acc.get("TotalCapacity"))
                    .or_else(|| acc.get("Quota")),
            )
            .unwrap_or(0.0);
            let pkg_remain = json_f64(
                acc.get("Remain")
                    .or_else(|| acc.get("remain"))
                    .or_else(|| acc.get("Remaining"))
                    .or_else(|| acc.get("Balance")),
            )
            .or_else(|| {
                let used = json_f64(acc.get("Used").or_else(|| acc.get("used")))?;
                Some((pkg_total - used).max(0.0))
            })
            .unwrap_or(0.0);

            total += pkg_total.max(0.0);
            remaining += pkg_remain.max(0.0);

            let name = acc
                .get("PackageName")
                .or_else(|| acc.get("packageName"))
                .or_else(|| acc.get("ResourceName"))
                .or_else(|| acc.get("PackageCode"))
                .and_then(Value::as_str)
                .unwrap_or("Package")
                .to_string();

            let expires_at = acc
                .get("PackageEndTime")
                .or_else(|| acc.get("EndTime"))
                .or_else(|| acc.get("ExpireTime"))
                .and_then(Value::as_str)
                .map(str::to_string);

            if let Some(exp) = &expires_at {
                let should_update = earliest_expiry
                    .as_ref()
                    .is_none_or(|cur| exp < cur);
                if should_update {
                    earliest_expiry = Some(exp.clone());
                }
            }

            packages.push(CreditPackage {
                name,
                remaining: pkg_remain.max(0.0),
                total: pkg_total.max(0.0),
                expires_at,
            });
        }
    }

    let used = (total - remaining).max(0.0);
    CreditsInfo {
        mode: "personal".to_string(),
        remaining: Some(remaining),
        total: Some(total),
        used: Some(used),
        unlimited: false,
        reset_time: earliest_expiry,
        unit: "credits".to_string(),
        packages,
    }
}

fn json_f64(val: Option<&Value>) -> Option<f64> {
    match val {
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}

fn truncate_msg(s: &str) -> String {
    let trimmed = s.trim();
    if trimmed.chars().count() <= 320 {
        trimmed.to_string()
    } else {
        let prefix: String = trimmed.chars().take(320).collect();
        format!("{prefix}…")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cn_personal_summary_credits_and_friendly_names() {
        let payload = json!({
            "code": 0,
            "data": {
                "data": {
                    "SubscriptionPackageCode": "TCACA_code_008_cfWoLwvjU4",
                    "SubscriptionPackageName": "Free Monthly",
                    "Packages": [
                        {
                            "PackageCode": "TCACA_code_007_nzdH5h4Nl0",
                            "CycleTotalCapacity": 7399.0,
                            "CycleRemainCapacity": 5525.07
                        },
                        {
                            "PackageCode": "TCACA_code_008_cfWoLwvjU4",
                            "CycleTotalCapacity": 500.0,
                            "CycleRemainCapacity": 500.0
                        }
                    ]
                }
            }
        });
        let parsed = parse_personal_summary_credits(&payload).expect("should parse summary credits");
        assert_eq!(parsed.mode, "personal");
        assert!((parsed.total.unwrap() - 7899.0).abs() < 1e-6);
        assert!((parsed.remaining.unwrap() - 6025.07).abs() < 1e-6);
        assert_eq!(parsed.packages.len(), 2);
        assert_eq!(parsed.packages[0].name, "Activity");
        assert_eq!(parsed.packages[1].name, "Free Monthly");
    }

    #[test]
    fn parses_rate_and_promotion_badges() {
        let payload = json!({
            "data": {
                "agents": [{ "name": "cli", "models": ["glm-5.2", "hy4flash-free", "kimi-k3-1"] }],
                "models": [
                    { "id": "glm-5.2", "name": "GLM-5.2", "credits": "x0.79",
                      "descriptionZh": "均衡之选", "maxInputTokens": 128000, "maxOutputTokens": 16000 },
                    { "id": "hy4flash-free", "name": "Hy4 flash", "credits": "x0.00",
                      "maxInputTokens": 128000, "maxOutputTokens": 16000 },
                    { "id": "kimi-k3-1", "name": "Kimi-K3", "credits": "x1.62",
                      "maxInputTokens": 128000, "maxOutputTokens": 16000 }
                ],
                "modelPromotions": [
                    { "id": "night", "enabled": true, "priority": 100,
                      "modelIds": ["glm-5.2"],
                      "badge": { "label": "夜间折扣", "color": "#009273" },
                      "discount": { "discountedCredits": "0.50x" },
                      "hover": { "textZh": "夜间 5 折" },
                      "schedule": { "timezone": "Asia/Shanghai", "daily": [{ "start": "0:00", "end": "23:59" }] } },
                    { "id": "expired", "enabled": true, "priority": 200,
                      "modelIds": ["hy4flash-free"],
                      "badge": { "label": "限时免费", "display": "activeOnly" },
                      "discount": { "discountedCredits": "0x" },
                      "schedule": { "timezone": "Asia/Shanghai",
                                    "validFrom": "2020-01-01T00:00:00+08:00",
                                    "validUntil": "2020-02-01T00:00:00+08:00" } }
                ],
                "modelTiers": [
                    { "id": "tier", "enabled": true, "priority": 20, "modelIds": ["kimi-k3-1"],
                      "badge": { "label": "订阅优先" },
                      "hover": { "textZh": "订阅会员优先调度" } }
                ]
            }
        });
        let models = parse_models_from_v3_config(&payload);
        assert_eq!(models.len(), 3);

        let glm = &models[0];
        assert!((glm.rate.unwrap() - 0.79).abs() < 1e-9);
        assert!(glm.discount_active);
        assert!((glm.effective_rate.unwrap() - 0.50).abs() < 1e-9);
        assert_eq!(glm.badges.len(), 1);
        assert_eq!(glm.badges[0].label, "夜间折扣");
        assert_eq!(glm.badges[0].color.as_deref(), Some("#009273"));
        assert!(glm.badges[0].active);
        assert_eq!(glm.description.as_deref(), Some("均衡之选"));

        let free = &models[1];
        assert!(free.is_free);
        assert!(free.badges.is_empty(), "expired activeOnly badge must be hidden");

        let kimi = &models[2];
        assert!((kimi.rate.unwrap() - 1.62).abs() < 1e-9);
        assert!(!kimi.discount_active);
        assert_eq!(kimi.badges.len(), 1);
        assert_eq!(kimi.badges[0].label, "订阅优先");
    }

    #[test]
    fn filters_single_char_internal_vendor_codes() {
        let payload = json!({
            "data": {
                "models": [
                    { "id": "hy4flash", "name": "Hy4Flash", "vendor": "j", "enabled": true },
                    { "id": "glm-5.4", "name": "GLM-5.4", "vendor": "zhipu", "enabled": true }
                ]
            }
        });
        let models = parse_models_from_v3_config(&payload);
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].vendor, None);
        assert_eq!(models[1].vendor.as_deref(), Some("zhipu"));
    }
}
