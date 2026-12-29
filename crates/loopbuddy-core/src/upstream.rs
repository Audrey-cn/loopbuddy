use chrono::{
    DateTime, Duration as ChronoDuration, FixedOffset, Local, NaiveDateTime, SecondsFormat,
    TimeZone, Timelike, Utc,
};
use reqwest::header::{
    AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue, ORIGIN, REFERER, USER_AGENT,
};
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
use crate::normalize::prepare_chat_body;

const CN_CHAT_BASE: &str = "https://copilot.tencent.com";
const CN_BILLING_BASE: &str = "https://www.codebuddy.cn";
const CN_WEB_BASE: &str = "https://www.workbuddy.cn";
const GLOBAL_BASE: &str = "https://www.workbuddy.ai";

// Limit ordinary metadata responses including the body, without limiting chat streams.
const METADATA_TIMEOUT: Duration = Duration::from_secs(20);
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
    /// UTC end of the selected discount's continuous active window, if known.
    pub discount_end_at: Option<String>,
    pub badges: Vec<ModelBadge>,
    pub is_free: bool,
    /// Only declared capabilities are reported. Missing capability metadata is unknown.
    pub supports_tools: Option<bool>,
    pub supports_vision: Option<bool>,
    pub supports_reasoning: Option<bool>,
    /// UTC instant when a promotion may change this model's price or badge.
    pub next_change_at: Option<String>,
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
    discount_end: Option<DateTime<Utc>>,
    next_change: Option<DateTime<Utc>>,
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
    /// Informational breakdowns. The upstream balance already accounts for these.
    pub reserved: Option<f64>,
    pub bonus: Option<f64>,
    /// Sum of positive, known credit balances with this exact next expiry.
    pub next_expiry_at: Option<String>,
    pub expiring_amount: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CreditPackage {
    pub name: String,
    pub remaining: Option<f64>,
    pub total: Option<f64>,
    pub unit: String,
    pub reserved: Option<f64>,
    pub reset_time: Option<String>,
    pub expires_at: Option<String>,
    pub expired: bool,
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
    /// with at most one 401 token refresh. Do not replay rejected requests.
    pub async fn chat_stream(&self, variant: Variant, raw_body: Value) -> Result<Response> {
        let mut cred = self.get_valid_credential(variant).await?;
        let mut refreshed_on_401 = false;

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

            return Err(BridgeError::Upstream {
                status: status.as_u16(),
                message: truncate_msg(&err_text),
            });
        }
    }

    /// Fetches the user's available models, promotion schedules and tiers from one snapshot.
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

            let resp = self
                .http
                .get(&url)
                .headers(headers)
                .timeout(METADATA_TIMEOUT)
                .send()
                .await?;
            let status = resp.status();
            let text = resp.text().await?;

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

        validate_metadata(&config_json)?;
        if !config_json.get("data").unwrap_or(&config_json)["models"].is_array() {
            return Err(invalid_metadata("missing model catalogue"));
        }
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

            // CN personal accounts use the summary endpoint. An explicit refusal or
            // malformed response must not trigger a second request to the legacy service.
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

                let resp = self
                    .http
                    .post(&url)
                    .headers(headers)
                    .json(&json!({}))
                    .timeout(METADATA_TIMEOUT)
                    .send()
                    .await?;
                let status = resp.status();
                let text = resp.text().await?;

                if status == StatusCode::UNAUTHORIZED && !refreshed && cred.refresh_token.is_some()
                {
                    refreshed = true;
                    cred = self.refresh_credential(variant, &cred).await?;
                    continue;
                }

                let parsed = billing_response(status, &text)?;
                return parse_personal_summary_credits(&parsed)
                    .ok_or_else(|| invalid_metadata("missing billing packages"));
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
                    format!(
                        "{}/v2/billing/meter/get-user-resource",
                        billing_base(is_global)
                    ),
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
            let resp = self
                .http
                .post(&url)
                .headers(headers)
                .json(&payload)
                .timeout(METADATA_TIMEOUT)
                .send()
                .await?;
            let status = resp.status();
            let text = resp.text().await?;

            if status == StatusCode::UNAUTHORIZED && !refreshed && cred.refresh_token.is_some() {
                refreshed = true;
                cred = self.refresh_credential(variant, &cred).await?;
                continue;
            }
            let parsed = billing_response(status, &text)?;
            return if is_cn_enterprise {
                let result = parse_enterprise_credits(&parsed);
                if result.unlimited || result.total.is_some() || result.used.is_some() {
                    Ok(result)
                } else {
                    Err(invalid_metadata("missing enterprise billing data"))
                }
            } else if legacy_accounts(&parsed).is_none() {
                Err(invalid_metadata("missing billing accounts"))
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

fn invalid_metadata(message: &str) -> BridgeError {
    BridgeError::Upstream {
        status: 502,
        message: message.into(),
    }
}

fn validate_metadata(root: &Value) -> Result<()> {
    for object in [root, &root["data"]] {
        if object
            .get("code")
            .is_some_and(|code| json_f64(Some(code)) != Some(0.0))
        {
            return Err(invalid_metadata("upstream rejected metadata request"));
        }
    }
    Ok(())
}

fn billing_response(status: StatusCode, text: &str) -> Result<Value> {
    if !status.is_success() {
        return Err(BridgeError::Upstream {
            status: status.as_u16(),
            message: "billing request failed".to_string(),
        });
    }
    let value = serde_json::from_str(text).map_err(|_| invalid_metadata("invalid billing JSON"))?;
    validate_metadata(&value)?;
    Ok(value)
}

/// Accept an unsigned multiplier with at most one x marker. Never strip arbitrary
/// characters: a tier name or a range containing digits is not a numeric price.
fn parse_rate_value(val: Option<&Value>) -> Option<f64> {
    let rate = match val? {
        Value::Number(n) => n.as_f64()?,
        Value::String(s) => {
            let raw = s.trim();
            let marker = ['x', 'X', '×'];
            let number = raw
                .strip_prefix(marker)
                .or_else(|| raw.strip_suffix(marker))
                .unwrap_or(raw)
                .trim();
            if !number.bytes().all(|c| c.is_ascii_digit() || c == b'.') {
                return None;
            }
            number.parse().ok()?
        }
        _ => return None,
    };
    (rate.is_finite() && rate >= 0.0).then_some(rate)
}

fn format_instant(instant: DateTime<Utc>) -> String {
    instant.to_rfc3339_opts(SecondsFormat::AutoSi, true)
}

fn china_offset() -> FixedOffset {
    FixedOffset::east_opt(8 * 3600).expect("UTC+8 is a valid offset")
}

/// Unknown time zones cannot safely be interpreted in the host's local time.
fn schedule_zone(zone: &str) -> Option<FixedOffset> {
    let upper = zone.trim().to_ascii_uppercase();
    match upper.as_str() {
        "ASIA/SHANGHAI" | "ASIA/CHONGQING" | "PRC" => Some(china_offset()),
        "UTC" | "GMT" | "Z" | "ETC/UTC" => FixedOffset::east_opt(0),
        zone => {
            let offset = zone
                .strip_prefix("UTC")
                .or_else(|| zone.strip_prefix("GMT"))
                .unwrap_or(zone);
            let (sign, digits) = if let Some(digits) = offset.strip_prefix('+') {
                (1, digits)
            } else {
                (-1, offset.strip_prefix('-')?)
            };
            let (hours, mins) = match digits.split_once(':') {
                Some(pair) => pair,
                None if digits.len() == 4 && digits.is_ascii() => digits.split_at(2),
                None => (digits, "00"),
            };
            if !(1..=2).contains(&hours.len())
                || mins.len() != 2
                || !hours
                    .bytes()
                    .chain(mins.bytes())
                    .all(|b| b.is_ascii_digit())
            {
                return None;
            }
            let (h, m) = (hours.parse::<i32>().ok()?, mins.parse::<i32>().ok()?);
            if h > 14 || m >= 60 || (h == 14 && m != 0) {
                return None;
            }
            FixedOffset::east_opt(sign * (h * 3600 + m * 60))
        }
    }
}

/// Only trust unzoned date-times when their source has a known time zone.
fn parse_instant(value: &Value, zone: Option<FixedOffset>) -> Option<DateTime<Utc>> {
    if let Some(raw) = value.as_str() {
        let text = raw.trim();
        if let Ok(instant) = DateTime::parse_from_rfc3339(text) {
            return Some(instant.to_utc());
        }
        for format in ["%Y-%m-%d %H:%M:%S%.f", "%Y-%m-%dT%H:%M:%S%.f"] {
            if let Ok(local) = NaiveDateTime::parse_from_str(text, format) {
                return Some(zone?.from_local_datetime(&local).single()?.to_utc());
            }
        }
    }
    let unix = value
        .as_i64()
        .or_else(|| value.as_str()?.trim().parse::<i64>().ok())?;
    match unix {
        1_000_000_000..=9_999_999_999 => DateTime::from_timestamp(unix, 0),
        1_000_000_000_000..=9_999_999_999_999 => DateTime::from_timestamp_millis(unix),
        _ => None,
    }
}

fn parse_hhmm(s: &str) -> Option<u32> {
    let (h, m) = s.trim().split_once(':')?;
    let (h, m) = (h.parse::<u32>().ok()?, m.parse::<u32>().ok()?);
    if m >= 60 || h > 24 || (h == 24 && m != 0) {
        return None;
    }
    Some(h * 60 + m)
}

#[derive(Debug, Default)]
struct Schedule {
    in_range: bool,
    active: bool,
    active_until: Option<DateTime<Utc>>,
    next_change: Option<DateTime<Utc>>,
}

/// Use half-open ranges and one clock value across all promotions in a snapshot.
/// Invalid dates and unsupported windows must not turn into permanent discounts.
fn schedule_status(schedule: Option<&Value>, now: DateTime<Utc>) -> Option<Schedule> {
    let Some(schedule) = schedule else {
        return Some(Schedule {
            in_range: true,
            active: true,
            ..Schedule::default()
        });
    };
    let fields = schedule.as_object()?;
    if !["validFrom", "validUntil", "daily"]
        .iter()
        .any(|key| fields.contains_key(*key))
    {
        return None;
    }
    let zone = match fields.get("timezone") {
        Some(tz) => schedule_zone(tz.as_str()?),
        None => Some(china_offset()),
    };
    let mut next_change = None;
    if let Some(until) = fields.get("validUntil") {
        let until = parse_instant(until, zone)?;
        if now >= until {
            return None;
        }
        next_change = Some(until);
    }
    if let Some(from) = fields.get("validFrom") {
        let from = parse_instant(from, zone)?;
        if next_change.is_some_and(|until| from >= until) {
            return None;
        }
        if now < from {
            return Some(Schedule {
                next_change: Some(from),
                ..Schedule::default()
            });
        }
    }
    let mut active = true;
    let mut active_until = next_change;
    if let Some(daily) = fields.get("daily") {
        let local = now.with_timezone(&zone?);
        let now_min = local.hour() * 60 + local.minute();
        let midnight = local.date_naive().and_hms_opt(0, 0, 0)?;
        let midnight = local
            .timezone()
            .from_local_datetime(&midnight)
            .single()?
            .to_utc();
        let mut open_windows = 0;
        let mut edges = Vec::new();
        for w in daily.as_array()? {
            let start = parse_hhmm(w.get("start")?.as_str()?)?;
            let end = parse_hhmm(w.get("end")?.as_str()?)?;
            if start >= 1440 || start == end {
                return None;
            }
            let open = if start < end {
                start <= now_min && now_min < end
            } else {
                now_min >= start || now_min < end
            };
            open_windows += i32::from(open);
            for (minute, delta) in [(start, 1), (end, -1)] {
                let edge = if minute <= now_min {
                    minute + 1440
                } else {
                    minute
                };
                let instant =
                    midnight.checked_add_signed(ChronoDuration::minutes(i64::from(edge)))?;
                next_change = Some(next_change.map_or(instant, |cur| cur.min(instant)));
                edges.push((instant, delta));
            }
        }
        active = open_windows > 0;
        if active {
            // Apply simultaneous starts before ends so touching windows stay continuous.
            edges.sort_unstable_by_key(|&(instant, delta)| (instant, -delta));
            for (instant, delta) in edges {
                open_windows += delta;
                if open_windows == 0 {
                    active_until = Some(active_until.map_or(instant, |until| until.min(instant)));
                    break;
                }
            }
        } else {
            active_until = None;
        }
    }
    Some(Schedule {
        in_range: true,
        active,
        active_until,
        next_change,
    })
}

/// A missing capability flag differs from an explicit false. Do not infer support
/// from a model's descriptive text, vendor, price or id.
fn capability(row: &Value, flags: &[&str], keys: &[&str]) -> Option<bool> {
    if let Some(flag) = flags
        .iter()
        .find_map(|flag| row.get(*flag).and_then(Value::as_bool))
    {
        return Some(flag);
    }
    let capabilities = row.get("capabilities")?;
    if let Some(list) = capabilities.as_array() {
        return list
            .iter()
            .filter_map(Value::as_str)
            .any(|v| keys.contains(&v))
            .then_some(true);
    }
    keys.iter()
        .find_map(|key| capabilities.get(*key).and_then(Value::as_bool))
}

/// Indexes `data.modelPromotions` + `data.modelTiers` by model id.
fn build_promo_index(data: &Value, now: DateTime<Utc>) -> HashMap<String, Vec<Promo>> {
    let mut index: HashMap<String, Vec<Promo>> = HashMap::new();
    for key in ["modelPromotions", "modelTiers"] {
        let Some(items) = data.get(key).and_then(Value::as_array) else {
            continue;
        };
        for item in items {
            if item
                .get("enabled")
                .is_some_and(|enabled| enabled.as_bool() != Some(true))
            {
                continue;
            }
            let Some(ids) = item.get("modelIds").and_then(Value::as_array) else {
                continue;
            };
            let badge = item.get("badge");
            let label = badge
                .and_then(|b| b.get("label"))
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let hover = item.get("hover");
            let discount = item.get("discount");
            let Some(schedule) = schedule_status(item.get("schedule"), now) else {
                continue;
            };
            let active_only =
                badge.and_then(|b| b.get("display")).and_then(Value::as_str) == Some("activeOnly");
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
                visible: !label.is_empty()
                    && if active_only {
                        schedule.active
                    } else {
                        schedule.in_range
                    },
                active: schedule.active,
                discount_end: schedule.active_until,
                next_change: schedule.next_change,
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
    parse_models_at(root, Utc::now())
}

fn parse_models_at(root: &Value, now: DateTime<Utc>) -> Vec<ModelInfo> {
    let data = root.get("data").filter(|v| v.is_object()).unwrap_or(root);
    let promos = build_promo_index(data, now);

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
        let mut discount_end_at = None;
        let next_change_at = model_promos
            .iter()
            .filter_map(|p| p.next_change)
            .min()
            .map(format_instant);
        for promo in &model_promos {
            if promo.active
                && let Some(discounted) = promo.discounted_rate
                && !discount_active
                && rate.is_none_or(|base| discounted < base)
            {
                effective_rate = Some(discounted);
                discount_active = true;
                discount_end_at = promo.discount_end.map(format_instant);
            }
            if !promo.visible {
                continue;
            }
            if let Some(previous) = badges.iter_mut().find(|b| b.label == promo.label) {
                previous.active |= promo.active;
                continue;
            }
            badges.push(ModelBadge {
                label: promo.label.clone(),
                color: promo.color.clone(),
                text: promo.text.clone(),
                active: promo.active,
            });
        }

        let is_free = effective_rate == Some(0.0);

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
            discount_end_at,
            badges,
            is_free,
            supports_tools: capability(
                row,
                &[
                    "supportsTools",
                    "supportsToolCalls",
                    "supportsFunctionCalling",
                    "supports_tools",
                ],
                &["tools", "tool_calls", "function_calling"],
            ),
            supports_vision: capability(row, &["supportsVision", "supports_vision"], &["vision"]),
            supports_reasoning: capability(
                row,
                &["supportsReasoning", "supports_reasoning"],
                &["reasoning"],
            ),
            next_change_at,
        });
    }

    result
}

fn billing_data(root: &Value) -> &Value {
    let first = root.get("data").unwrap_or(root);
    first.get("data").filter(|v| v.is_object()).unwrap_or(first)
}

fn field<'a>(row: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    keys.iter()
        .find_map(|key| row.get(*key).filter(|v| !v.is_null()))
}

fn text_field<'a>(row: &'a Value, keys: &[&str]) -> Option<&'a str> {
    field(row, keys)?
        .as_str()
        .map(str::trim)
        .filter(|v| !v.is_empty())
}

fn amount(row: &Value, keys: &[&str]) -> Option<f64> {
    json_f64(field(row, keys)).filter(|v| *v >= 0.0)
}

fn instant_field(row: &Value, keys: &[&str], zone: Option<FixedOffset>) -> Option<DateTime<Utc>> {
    parse_instant(field(row, keys)?, zone)
}

const RESET_FIELDS: &[&str] = &[
    "CycleResetTime",
    "cycleResetTime",
    "cycle_reset_time",
    "ResetTime",
];
const RESERVED_FIELDS: &[&str] = &["CycleFrozenCapacity", "FrozenCapacity"];
const REMAIN_FIELDS: &[&str] = &[
    "CycleCapacityRemainPrecise",
    "CycleRemainCapacity",
    "Remain",
    "remain",
    "Remaining",
    "Balance",
];

fn parse_enterprise_credits(root: &Value) -> CreditsInfo {
    parse_enterprise_at(root, Utc::now())
}

fn parse_enterprise_at(root: &Value, now: DateTime<Utc>) -> CreditsInfo {
    let data = billing_data(root);
    let limit = json_f64(field(data, &["limitNum", "limit_num"]));
    let used = amount(data, &["credit", "used_num"]);
    let unlimited = limit.is_some_and(|v| v < 0.0);
    let total = limit.filter(|v| *v >= 0.0);
    CreditsInfo {
        mode: "enterprise".to_string(),
        remaining: total.zip(used).map(|(limit, used)| (limit - used).max(0.0)),
        total,
        used,
        unlimited,
        reset_time: instant_field(data, RESET_FIELDS, Some(china_offset()))
            .filter(|date| *date > now)
            .map(format_instant),
        unit: "credits".to_string(),
        packages: Vec::new(),
        reserved: amount(data, RESERVED_FIELDS),
        bonus: None,
        next_expiry_at: None,
        expiring_amount: None,
    }
}

fn parse_personal_summary_credits(root: &Value) -> Option<CreditsInfo> {
    parse_summary_at(root, Utc::now())
}

fn parse_summary_at(root: &Value, now: DateTime<Utc>) -> Option<CreditsInfo> {
    let data = billing_data(root);
    let packages = package_rows(data.get("Packages")?)?;
    Some(personal_balance(data, packages, Some(china_offset()), now))
}

fn package_rows(value: &Value) -> Option<&[Value]> {
    let rows = value.as_array()?;
    rows.iter().all(Value::is_object).then_some(rows.as_slice())
}

fn legacy_data(root: &Value) -> &Value {
    root.pointer("/data/Response/Data")
        .or_else(|| root.pointer("/Response/Data"))
        .unwrap_or_else(|| billing_data(root))
}

fn legacy_accounts(root: &Value) -> Option<&[Value]> {
    package_rows(field(legacy_data(root), &["Accounts", "accounts"])?)
}

fn parse_personal_credits(root: &Value) -> CreditsInfo {
    let data = legacy_data(root);
    // International responses without an explicit time zone cannot be interpreted
    // as Chinese local time. An absolute timestamp is still usable.
    let zone = text_field(data, &["TimeZone", "timezone"]).and_then(schedule_zone);
    personal_balance(
        data,
        legacy_accounts(root).unwrap_or_default(),
        zone,
        Utc::now(),
    )
}

fn unit(row: &Value) -> &str {
    // Earlier responses omitted CapacityUnit for credit packages.
    match row
        .get("CapacityUnit")
        .or_else(|| row.get("Unit"))
        .or_else(|| row.get("unit"))
    {
        None => "credits",
        Some(value) => match value.as_str().map(str::trim) {
            Some(raw) if raw.eq_ignore_ascii_case("credits") => "credits",
            Some(raw) if !raw.is_empty() => raw,
            _ => "unknown",
        },
    }
}

/// An unknown component makes its own aggregate unknown. An explicit zero is
/// meaningful, whereas an empty list offers no evidence of a zero balance.
fn sum_known(mut values: impl Iterator<Item = Option<f64>>) -> Option<f64> {
    let first = values.next()??;
    values.try_fold(first, |sum, value| {
        let next = sum + value?;
        next.is_finite().then_some(next)
    })
}

fn personal_balance(
    data: &Value,
    rows: &[Value],
    zone: Option<FixedOffset>,
    now: DateTime<Utc>,
) -> CreditsInfo {
    let subscription = text_field(data, &["SubscriptionPackageCode"]);
    let mut packages = Vec::with_capacity(rows.len());
    let mut next_expiry = None;
    let mut expiring_amount = None;
    let mut next_reset = None;
    for row in rows {
        let code = text_field(row, &["PackageCode"]).unwrap_or("");
        let kind = text_field(row, &["Kind"]);
        let is_reward = kind == Some("benefit");
        let is_subscription =
            !is_reward && (subscription == Some(code) || kind == Some("plan_base"));
        let name = text_field(row, &["PackageName", "packageName", "ResourceName"])
            .or_else(|| {
                if is_subscription {
                    text_field(data, &["SubscriptionPackageName"])
                } else {
                    None
                }
            })
            .map(str::to_owned)
            .unwrap_or_else(|| friendly_package_name(code));
        let total = amount(
            row,
            &[
                "CycleCapacitySizePrecise",
                "CycleTotalCapacity",
                "Total",
                "total",
                "TotalCapacity",
                "Quota",
            ],
        );
        let remaining = if field(row, REMAIN_FIELDS).is_some() {
            amount(row, REMAIN_FIELDS)
        } else {
            total
                .zip(amount(row, &["Used", "used"]))
                .map(|(total, used)| (total - used).max(0.0))
        };
        let cycle_end = instant_field(row, &["CycleEndTime"], zone);
        let expiry = instant_field(
            row,
            &["PackageEndTime", "EndTime", "ExpireTime", "ExpiresAt"],
            zone,
        )
        .or(if is_reward { cycle_end } else { None });
        let expired = expiry.is_some_and(|date| date <= now);
        // A subscription's CycleEndTime is inclusive. A gift's package end or
        // reward cycle end is never a subscription reset.
        let reset = instant_field(row, RESET_FIELDS, zone)
            .or_else(|| {
                cycle_end
                    .filter(|_| is_subscription)?
                    .checked_add_signed(ChronoDuration::seconds(1))
            })
            .filter(|date| !expired && !is_reward && *date > now);
        let unit = unit(row);
        if unit == "credits" && !expired {
            next_reset = next_reset.into_iter().chain(reset).min();
            if let (Some(date), Some(balance)) = (expiry, remaining.filter(|v| *v > 0.0)) {
                if next_expiry.is_none_or(|earliest| date < earliest) {
                    next_expiry = Some(date);
                    expiring_amount = Some(balance);
                } else if next_expiry == Some(date) {
                    expiring_amount = expiring_amount
                        .map(|sum| sum + balance)
                        .filter(|v| v.is_finite());
                }
            }
        }
        packages.push(CreditPackage {
            name,
            remaining,
            total,
            unit: unit.to_owned(),
            reserved: amount(row, RESERVED_FIELDS),
            reset_time: reset.map(format_instant),
            expires_at: expiry.map(format_instant),
            expired,
        });
    }

    let active = packages
        .iter()
        .filter(|pkg| !pkg.expired && pkg.unit == "credits");
    let remaining = sum_known(active.clone().map(|pkg| pkg.remaining));
    let total = sum_known(active.clone().map(|pkg| pkg.total));
    let reserved = amount(data, RESERVED_FIELDS).or_else(|| {
        sum_known(
            active
                .filter(|pkg| pkg.reserved.is_some())
                .map(|pkg| pkg.reserved),
        )
    });
    // CreditGroups is an alternate breakdown of the same packages.
    let bonus = data
        .get("CreditGroups")
        .and_then(Value::as_array)
        .and_then(|groups| {
            sum_known(
                groups
                    .iter()
                    .filter(|row| row["Kind"] == "benefit" && unit(row) == "credits")
                    .map(|row| amount(row, REMAIN_FIELDS)),
            )
        });
    CreditsInfo {
        mode: "personal".to_string(),
        remaining,
        total,
        used: total
            .zip(remaining)
            .map(|(total, remaining)| (total - remaining).max(0.0)),
        unlimited: false,
        reset_time: instant_field(data, RESET_FIELDS, zone)
            .filter(|date| *date > now)
            .or(next_reset)
            .map(format_instant),
        unit: "credits".to_string(),
        packages,
        reserved,
        bonus,
        next_expiry_at: next_expiry.map(format_instant),
        expiring_amount,
    }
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

fn json_f64(val: Option<&Value>) -> Option<f64> {
    match val? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
    .filter(|v| v.is_finite())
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

    fn at(time: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(time).unwrap().to_utc()
    }

    #[test]
    fn distinguish_unknown_from_zero() {
        let parse =
            |row| parse_personal_summary_credits(&json!({"data":{"Packages":[row]}})).unwrap();
        let zero = parse(json!({"CycleTotalCapacity":"100","CycleRemainCapacity":"0"}));
        let missing = parse(json!({"CycleTotalCapacity":"100"}));
        assert_eq!((zero.remaining, zero.used), (Some(0.0), Some(100.0)));
        assert_eq!((missing.remaining, missing.used), (None, None));
        assert_eq!(missing.total, Some(100.0));
        assert_eq!(missing.packages[0].remaining, None);
        let invalid = parse(json!({"CycleTotalCapacity":"NaN","CycleRemainCapacity":"inf"}));
        assert_eq!((invalid.total, invalid.remaining), (None, None));
        let partial = parse_personal_summary_credits(&json!({"data":{"Packages":[
            {"CycleTotalCapacity":5,"CycleRemainCapacity":4},{"CycleTotalCapacity":8}
        ]}}))
        .unwrap();
        assert_eq!((partial.remaining, partial.total), (None, Some(13.0)));
        let empty = parse_personal_summary_credits(&json!({"data":{"Packages":[]}})).unwrap();
        assert_eq!((empty.total, empty.remaining), (None, None));
    }

    #[test]
    fn avoid_adding_unrelated_units() {
        let view = parse_personal_summary_credits(&json!({"data":{"Packages":[
            {"CapacityUnit":"credits","CycleTotalCapacity":"100","CycleRemainCapacity":"40"},
            {"CapacityUnit":"minutes","CycleTotalCapacity":"30","CycleRemainCapacity":"10"}
        ]}}))
        .unwrap();
        assert_eq!((view.remaining, view.total), (Some(40.0), Some(100.0)));
        assert_eq!(view.packages[1].unit, "minutes");
        assert_eq!(view.packages[1].remaining, Some(10.0));
        let unknown = parse_personal_summary_credits(&json!({"data":{"Packages":[
            {"CapacityUnit":null,"CycleRemainCapacity":10}
        ]}}))
        .unwrap();
        assert_eq!(unknown.remaining, None);
        assert_eq!(unknown.packages[0].unit, "unknown");
        assert!(parse_personal_summary_credits(&json!({"Packages":[null]})).is_none());
    }

    #[test]
    fn distinguish_reset_from_package_expiry() {
        let fixture = json!({"data":{"accounts":[
            {"PackageName":"gift","Total":5,"Remain":0,"EndTime":"2030-01-02T00:00:00Z"},
            {"PackageName":"plan","Total":100,"Remain":85,"EndTime":"2030-01-30T00:00:00Z"}
        ]}});
        let data = legacy_data(&fixture);
        let view = personal_balance(
            data,
            legacy_accounts(&fixture).unwrap(),
            None,
            at("2030-01-01T00:00:00Z"),
        );
        assert_eq!(view.reset_time, None);
        assert_eq!(view.next_expiry_at.as_deref(), Some("2030-01-30T00:00:00Z"));
        assert_eq!(view.expiring_amount, Some(85.0));
    }

    #[test]
    fn reward_and_reserved_are_already_included_and_only_future_positive_grants_expire() {
        let payload = json!({"data": {
            "SubscriptionPackageCode":"plan",
            "Packages":[
                {"PackageCode":"plan","CycleTotalCapacity":100,"CycleRemainCapacity":"35.25",
                    "CycleFrozenCapacity":"2.5","CycleEndTime":"2030-01-31 23:59:59"},
                {"Kind":"benefit","CycleTotalCapacity":8,"CycleRemainCapacity":5,
                    "CycleEndTime":"2030-01-03 08:00:00"},
                {"CycleTotalCapacity":10,"CycleRemainCapacity":2,"ExpireTime":"2030-01-02T19:00:00-05:00"},
                {"CycleTotalCapacity":15,"CycleRemainCapacity":7,"PackageEndTime":1893628800000_i64},
                {"CycleTotalCapacity":20,"CycleRemainCapacity":5,"EndTime":"2030-01-04T00:00:00Z"},
                {"CycleTotalCapacity":5,"CycleRemainCapacity":0,"EndTime":"2030-01-02T00:00:00Z"},
                {"CycleTotalCapacity":9,"CycleRemainCapacity":8,"EndTime":"2030-01-01T00:00:00Z"},
                {"CapacityUnit":"minutes","CycleRemainCapacity":5,"EndTime":"2030-01-02T00:00:00Z"}
            ],
            "CreditGroups":[
                {"Kind":"benefit","CycleRemainCapacity":"5","CapacityUnit":"credits"},
                {"Kind":"plan_base","CycleRemainCapacity":35.25},
                {"Kind":"benefit","CycleRemainCapacity":"20","CapacityUnit":"minutes"}
            ]
        }});
        let view = parse_summary_at(&payload, at("2030-01-01T00:00:00Z")).unwrap();
        assert_eq!(view.remaining, Some(54.25));
        assert_eq!(view.total, Some(158.0));
        assert_eq!(view.bonus, Some(5.0));
        assert_eq!(view.reserved, Some(2.5));
        assert_eq!(view.reset_time.as_deref(), Some("2030-01-31T16:00:00Z"));
        assert_eq!(view.next_expiry_at.as_deref(), Some("2030-01-03T00:00:00Z"));
        assert_eq!(view.expiring_amount, Some(14.0));
        assert!(view.packages[6].expired);
        let later = parse_summary_at(&payload, at("2030-01-03T00:00:00Z")).unwrap();
        assert_eq!(later.expiring_amount, Some(5.0));
        assert_eq!(later.remaining, Some(40.25));
    }

    #[test]
    fn missing_amount_or_bad_date_does_not_generate_a_countdown() {
        let data = json!({"Packages":[
            {"CycleTotalCapacity":10,"ExpireTime":"2030-01-02T12:00:00Z"},
            {"CycleRemainCapacity":5,"ExpireTime":"bad date"},
            {"CycleRemainCapacity":5,"CycleEndTime":"2030-01-02 14:00:00"}
        ], "CreditGroups":[{"Kind":"benefit","CycleRemainCapacity":"invalid"}]});
        let view = parse_summary_at(&data, at("2030-01-01T00:00:00Z")).unwrap();
        assert_eq!(view.bonus, None);
        assert_eq!(view.expiring_amount, None);
        assert_eq!(view.next_expiry_at, None);
        assert_eq!(view.reset_time, None);
        assert_eq!(parse_instant(&json!("2030-01-02 12:00:00"), None), None);
        assert_eq!(
            parse_instant(&json!("1893628800"), None),
            Some(at("2030-01-03T00:00:00Z"))
        );
    }

    #[test]
    fn legacy_and_enterprise_balances_require_known_inputs() {
        let legacy = parse_personal_credits(&json!({"data":{"Response":{"Data":{"Accounts":[
            {"Total":20,"Used":3},{"Total":10,"Used":1,"Unit":"minutes"}
        ]}}}}));
        assert_eq!(legacy.remaining, Some(17.0));
        let missing = parse_enterprise_credits(&json!({"limitNum":100}));
        assert_eq!(missing.remaining, None);
        assert!(parse_enterprise_credits(&json!({"limitNum":-1})).unlimited);
        let enterprise = parse_enterprise_at(
            &json!({"data":{"data":{
                "limit_num":"300","used_num":300,"cycle_reset_time":"2030-01-01 09:30:00"
            }}}),
            at("2030-01-01T00:00:00Z"),
        );
        assert_eq!(enterprise.remaining, Some(0.0));
        assert_eq!(
            enterprise.reset_time.as_deref(),
            Some("2030-01-01T01:30:00Z")
        );
    }

    #[test]
    fn metadata_rejection_is_an_error_even_when_http_succeeds() {
        assert!(
            billing_response(StatusCode::OK, r#"{"code":10085,"data":{"Packages":[]}}"#).is_err()
        );
        assert!(billing_response(StatusCode::OK, "bad data").is_err());
        assert!(billing_response(StatusCode::OK, r#"{"code":0,"data":{"Packages":[]}}"#).is_ok());
        let error = billing_response(StatusCode::FORBIDDEN, "details").unwrap_err();
        assert_eq!(error.status_code(), StatusCode::FORBIDDEN);
        assert!(!error.to_string().contains("details"));
    }

    #[test]
    fn model_capabilities_and_prices_are_only_reported_from_explicit_metadata() {
        let payload = json!({"models":[
            {"id":"free-vision-reasoning","credits":"tier 1"},
            {"id":"model","credits":"0.50×","supportsTools":false,
             "capabilities":{"vision":true,"reasoning":"not known"}},
            {"id":"another","capabilities":["tool_calls","reasoning"]}
        ]});
        let models = parse_models_from_v3_config(&payload);
        assert_eq!(models[0].rate, None);
        assert!(!models[0].is_free);
        assert_eq!(models[0].supports_vision, None);
        assert_eq!(models[0].supports_reasoning, None);
        assert_eq!(models[1].rate, Some(0.5));
        assert_eq!(models[1].supports_tools, Some(false));
        assert_eq!(models[1].supports_vision, Some(true));
        assert_eq!(models[1].supports_reasoning, None);
        assert_eq!(models[2].supports_tools, Some(true));
        assert_eq!(models[2].supports_reasoning, Some(true));
        assert_eq!(models[2].supports_vision, None);
        for bad in ["-1x", "1-2x", "NaN", "0 x 2", "", "1xx", "0 credits"] {
            assert_eq!(parse_rate_value(Some(&json!(bad))), None, "{bad}");
        }
        assert!(
            parse_models_from_v3_config(&json!({
                "models":[{"id":"unavailable"}],"agents":[{"name":"cli","models":[]}]
            }))
            .is_empty()
        );
    }

    #[test]
    fn preview_crosses_midnight_and_recomputes_at_inclusive_start_exclusive_end() {
        let payload = json!({"models":[{"id":"model","credits":1}],
            "modelPromotions":[{"modelIds":["model"],"badge":{"label":"夜间","display":"activeOnly"},
            "discount":{"discountedCredits":0},
            "schedule":{"timezone":"Asia/Shanghai","daily":[{"start":"22:00","end":"06:00"}],
                "validFrom":"2030-01-01T21:00:00+08:00","validUntil":"2030-01-02T23:00:00+08:00"}}]});
        let model = |now| parse_models_at(&payload, at(now)).remove(0);
        let before = model("2030-01-01T13:59:59Z");
        assert_eq!(
            before.next_change_at.as_deref(),
            Some("2030-01-01T14:00:00Z")
        );
        assert_eq!(before.effective_rate, Some(1.0));
        assert!(before.badges.is_empty());
        let start = model("2030-01-01T14:00:00Z");
        assert_eq!(
            start.next_change_at.as_deref(),
            Some("2030-01-01T22:00:00Z")
        );
        assert!(start.is_free && start.discount_active);
        assert_eq!(start.discount_end_at, start.next_change_at);
        assert_eq!(before.discount_end_at, None);
        assert_eq!(
            model("2030-01-02T22:00:00+08:00")
                .discount_end_at
                .as_deref(),
            Some("2030-01-02T15:00:00Z")
        );
        assert!(model("2030-01-02T01:00:00+08:00").is_free);
        assert_eq!(model("2030-01-02T06:00:00+08:00").effective_rate, Some(1.0));
        assert_eq!(
            model("2030-01-02T22:00:00+08:00").next_change_at.as_deref(),
            Some("2030-01-02T15:00:00Z")
        );
        let expired = model("2030-01-02T23:00:00+08:00");
        assert_eq!(expired.next_change_at, None);
        assert!(!expired.discount_active);
        assert_eq!(expired.discount_end_at, None);
    }

    #[test]
    fn selected_discount_end_spans_touching_and_overlapping_windows() {
        let mut payload = json!({"models":[{"id":"model","credits":1}],
        "modelPromotions":[
            {"modelIds":["model"],"discount":{"discountedCredits":0},
             "schedule":{"validUntil":"2030-01-01T01:30:00Z"}},
            {"modelIds":["model"],"priority":1,"discount":{"discountedCredits":0.5},
             "schedule":{"timezone":"UTC","daily":[
                {"start":"23:00","end":"02:00"},
                {"start":"01:00","end":"03:00"},
                {"start":"03:00","end":"04:00"}]}}
        ]});
        let now = at("2030-01-01T00:30:00Z");
        let selected = parse_models_at(&payload, now).remove(0);
        assert_eq!(selected.effective_rate, Some(0.5));
        assert_eq!(
            selected.next_change_at.as_deref(),
            Some("2030-01-01T01:00:00Z")
        );
        assert_eq!(
            selected.discount_end_at.as_deref(),
            Some("2030-01-01T04:00:00Z")
        );
        payload["modelPromotions"][1]["schedule"]["daily"] =
            json!([{"start":"00:00","end":"24:00"}]);
        assert_eq!(parse_models_at(&payload, now)[0].discount_end_at, None);
        payload["modelPromotions"][1]["schedule"]["validUntil"] = json!("2030-01-02T10:00:00Z");
        assert_eq!(
            parse_models_at(&payload, now)[0].discount_end_at.as_deref(),
            Some("2030-01-02T10:00:00Z")
        );
    }

    #[test]
    fn malformed_promotion_cannot_claim_a_discount() {
        let now = at("2030-01-01T12:00:00Z");
        for schedule in [
            json!({"timezone":"Unknown","daily":[{"start":"00:00","end":"24:00"}]}),
            json!({"validUntil":"invalid"}),
            json!({"daily":[{"start":"00:00","end":"25:00"}]}),
            json!({"weekly":true}),
        ] {
            assert!(schedule_status(Some(&schedule), now).is_none());
        }
        let promo = json!({"timezone":"UTC+08:00","validFrom":"2030-01-01 21:00:00"});
        let future = schedule_status(Some(&promo), now).unwrap();
        assert!(!future.active);
        assert_eq!(future.next_change, Some(at("2030-01-01T13:00:00Z")));
    }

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
        let parsed =
            parse_personal_summary_credits(&payload).expect("should parse summary credits");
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
        let models = parse_models_at(&payload, at("2030-01-01T12:00:00Z"));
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
        assert!(
            free.badges.is_empty(),
            "expired activeOnly badge must be hidden"
        );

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
