use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::config::{ConfigStore, Variant, redact_secret, write_secret_file};
use crate::crypto::{ElectronKeyProvider, classify_auth_field};
use crate::error::{BridgeError, Result};

/// Threshold used to distinguish Unix seconds from Unix milliseconds (`> 10^12`).
const MILLIS_THRESHOLD: i64 = 1_000_000_000_000;

/// Refresh proactively 5 minutes before token expiry.
pub const REFRESH_MARGIN_MS: i64 = 300_000;

/// Decrypted in-memory WorkBuddy credential.
///
/// `Debug` redacts `access_token` and `refresh_token` so secrets can never appear in logs.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Credential {
    pub access_token: String,
    pub refresh_token: Option<String>,
    /// Expiration timestamp in Unix milliseconds.
    pub expires_at_ms: i64,
    pub refresh_expires_at_ms: Option<i64>,
    pub domain: Option<String>,
    pub uid: Option<String>,
    pub enterprise_id: Option<String>,
    pub nickname: Option<String>,
}

impl fmt::Debug for Credential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credential")
            .field("access_token", &redact_secret(&self.access_token))
            .field(
                "refresh_token",
                &self.refresh_token.as_deref().map(redact_secret),
            )
            .field("expires_at_ms", &self.expires_at_ms)
            .field("refresh_expires_at_ms", &self.refresh_expires_at_ms)
            .field("domain", &self.domain)
            .field("uid", &self.uid)
            .field("enterprise_id", &self.enterprise_id)
            .field("nickname", &self.nickname)
            .finish()
    }
}

/// Safe, secret-free summary of a WorkBuddy account exposed to UI / status endpoints.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AccountSummary {
    pub variant: Variant,
    pub region: String,
    pub uid: Option<String>,
    pub nickname: Option<String>,
    pub enterprise_id: Option<String>,
    pub domain: Option<String>,
    pub expires_at_ms: i64,
    pub is_expired: bool,
    pub source: String,
}

impl Credential {
    /// Returns `true` if `domain` belongs to the international WorkBuddy AI service.
    pub fn is_global_region(&self, fallback_variant: Variant) -> bool {
        if let Some(domain) = self.domain.as_deref() {
            let host = normalize_domain_host(domain);
            if host == "workbuddy.ai" || host.ends_with(".workbuddy.ai") {
                return true;
            }
            if !host.is_empty() {
                return false;
            }
        }
        fallback_variant == Variant::Global
    }

    pub fn needs_refresh(&self, now_ms: i64) -> bool {
        self.expires_at_ms > 0 && self.expires_at_ms <= now_ms + REFRESH_MARGIN_MS
    }

    pub fn is_expired(&self, now_ms: i64) -> bool {
        self.expires_at_ms > 0 && self.expires_at_ms <= now_ms
    }

    pub fn summary(&self, variant: Variant, source: &str) -> AccountSummary {
        let now = now_unix_ms();
        let region = if self.is_global_region(variant) {
            "global"
        } else {
            "cn"
        };
        AccountSummary {
            variant,
            region: region.to_string(),
            uid: self.uid.clone(),
            nickname: self.nickname.clone(),
            enterprise_id: self.enterprise_id.clone(),
            domain: self.domain.clone(),
            expires_at_ms: self.expires_at_ms,
            is_expired: self.is_expired(now),
            source: source.to_string(),
        }
    }
}

/// Returns current wall-clock time in Unix milliseconds.
pub fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Normalizes a timestamp that may be expressed in seconds or milliseconds into Unix milliseconds.
pub fn normalize_timestamp_ms(raw: i64) -> i64 {
    if raw <= 0 {
        0
    } else if raw > MILLIS_THRESHOLD {
        raw
    } else {
        raw.saturating_mul(1000)
    }
}

fn normalize_domain_host(raw: &str) -> String {
    let trimmed = raw.trim().to_ascii_lowercase();
    let without_scheme = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .unwrap_or(&trimmed);
    let host_and_port = without_scheme.split('/').next().unwrap_or("");
    host_and_port.split(':').next().unwrap_or("").to_string()
}

fn desktop_auth_freshness(path: &Path) -> Option<(i64, i64)> {
    let raw = fs::read_to_string(path).ok()?;
    let root: Value = serde_json::from_str(&raw).ok()?;
    let auth_obj = root.get("auth").filter(|v| v.is_object()).unwrap_or(&root);
    let expires_ms = value_as_i64(
        auth_obj
            .get("expiresAt")
            .or_else(|| auth_obj.get("expires_at")),
    )
    .map(normalize_timestamp_ms)
    .unwrap_or(0);
    let last_refresh_ms = value_as_i64(
        auth_obj
            .get("lastRefreshTime")
            .or_else(|| auth_obj.get("last_refresh_time")),
    )
    .map(normalize_timestamp_ms)
    .unwrap_or(0);
    let mtime_ms = fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    Some((expires_ms, last_refresh_ms.max(mtime_ms)))
}

/// Candidate desktop auth paths for `variant` on the current OS.
fn desktop_auth_candidates(variant: Variant, home: &Path) -> Vec<PathBuf> {
    let filename = variant.desktop_filename();
    let mut candidates = Vec::new();
    if let Some(config_dir) = dirs::config_dir() {
        candidates.push(
            config_dir
                .join("CodeBuddyExtension/Data/Public/auth")
                .join(filename),
        );
    }
    #[cfg(target_os = "macos")]
    candidates.push(
        home.join("Library/Application Support/CodeBuddyExtension/Data/Public/auth")
            .join(filename),
    );
    candidates.push(home.join(".workbuddy/auth").join(filename));
    candidates
}

/// Resolves the freshest desktop auth file path for `variant`.
///
/// Honors `WORKBUDDY_AUTH_FILE` (CN) / `WORKBUDDY_AI_AUTH_FILE` (Global) if set; otherwise probes
/// the platform config directory, macOS `CodeBuddyExtension` directory and `~/.workbuddy/auth`,
/// returning whichever holds the fresher token (later `expiresAt` / refresh timestamp).
pub fn resolve_desktop_auth_path(variant: Variant) -> Result<PathBuf> {
    if let Ok(override_path) = std::env::var(variant.auth_env_var()) {
        let trimmed = override_path.trim();
        if !trimmed.is_empty() {
            return Ok(PathBuf::from(trimmed));
        }
    }

    let home = dirs::home_dir()
        .ok_or_else(|| BridgeError::Config("could not determine user home directory".into()))?;
    let candidates = desktop_auth_candidates(variant, &home);

    let cands: Vec<(PathBuf, (i64, i64))> = candidates
        .iter()
        .filter(|p| p.is_file())
        .map(|p| (p.clone(), desktop_auth_freshness(p).unwrap_or((0, 0))))
        .collect();

    if cands.is_empty() {
        return Ok(candidates
            .first()
            .cloned()
            .unwrap_or_else(|| home.join(".workbuddy/auth").join(variant.desktop_filename())));
    }

    let best = cands
        .into_iter()
        .max_by_key(|(_, score)| *score)
        .map(|(p, _)| p)
        .unwrap_or_else(|| home.join(".workbuddy/auth").join(variant.desktop_filename()));
    Ok(best)
}

/// Reads and decrypts (if needed) a WorkBuddy desktop auth JSON file in **strict read-only** mode.
pub async fn read_desktop_auth_file(
    path: &Path,
    variant: Variant,
    key_provider: &ElectronKeyProvider,
) -> Result<Credential> {
    if !path.is_file() {
        return Err(BridgeError::AuthNotFound {
            path: path.to_path_buf(),
            variant,
        });
    }

    let raw = fs::read_to_string(path)?;
    parse_desktop_auth_json(&raw, variant, key_provider).await
}

/// Parses WorkBuddy desktop auth JSON (supports both nested `{auth, account}` and flat shapes,
/// and both plaintext `< 5.6` and `$wbEncrypted` `>= 5.6` token fields).
pub async fn parse_desktop_auth_json(
    raw: &str,
    variant: Variant,
    key_provider: &ElectronKeyProvider,
) -> Result<Credential> {
    let root: Value = serde_json::from_str(raw)?;
    let auth_obj = root.get("auth").filter(|v| v.is_object()).unwrap_or(&root);
    let account_obj = root
        .get("account")
        .filter(|v| v.is_object())
        .unwrap_or(&root);

    let access_val = auth_obj
        .get("accessToken")
        .or_else(|| auth_obj.get("access_token"))
        .ok_or_else(|| BridgeError::AuthInvalid("missing 'accessToken' field".into()))?;
    let access_field = classify_auth_field(access_val, "accessToken")?
        .ok_or_else(|| BridgeError::AuthInvalid("'accessToken' field is empty".into()))?;
    let access_token = key_provider.open_field(access_field, variant).await?;

    let refresh_token = match auth_obj
        .get("refreshToken")
        .or_else(|| auth_obj.get("refresh_token"))
    {
        Some(val) => match classify_auth_field(val, "refreshToken")? {
            Some(field) => Some(key_provider.open_field(field, variant).await?),
            None => None,
        },
        None => None,
    };

    let expires_at_raw = value_as_i64(
        auth_obj
            .get("expiresAt")
            .or_else(|| auth_obj.get("expires_at")),
    )
    .unwrap_or(0);
    let expires_at_ms = normalize_timestamp_ms(expires_at_raw);

    let refresh_expires_at_ms = value_as_i64(
        auth_obj
            .get("refreshExpiresAt")
            .or_else(|| auth_obj.get("refresh_expires_at")),
    )
    .map(normalize_timestamp_ms)
    .filter(|&ts| ts > 0);

    let domain = non_empty_string(auth_obj.get("domain"))
        .or_else(|| non_empty_string(account_obj.get("domain")));
    let uid = non_empty_string(account_obj.get("uid"))
        .or_else(|| non_empty_string(account_obj.get("userId")))
        .or_else(|| non_empty_string(auth_obj.get("uid")));
    let enterprise_id = non_empty_string(account_obj.get("enterpriseId"))
        .or_else(|| non_empty_string(account_obj.get("enterprise_id")))
        .or_else(|| non_empty_string(auth_obj.get("enterpriseId")));
    let nickname = non_empty_string(account_obj.get("nickname"))
        .or_else(|| non_empty_string(account_obj.get("nickName")))
        .or_else(|| non_empty_string(account_obj.get("name")));

    Ok(Credential {
        access_token,
        refresh_token,
        expires_at_ms,
        refresh_expires_at_ms,
        domain,
        uid,
        enterprise_id,
        nickname,
    })
}

fn non_empty_string(val: Option<&Value>) -> Option<String> {
    match val {
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        Some(Value::Number(n)) => Some(n.to_string()),
        _ => None,
    }
}

fn value_as_i64(val: Option<&Value>) -> Option<i64> {
    match val {
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Some(Value::String(s)) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

/// Reads the freshest credential across the read-only desktop auth file and the bridge-owned
/// `0600` token cache (`~/.config/loopbuddy/token-cache-<variant>.json`).
///
/// The desktop auth file is NEVER modified.
#[derive(Debug, Clone)]
pub struct AuthStore {
    config_store: ConfigStore,
    key_provider: Arc<ElectronKeyProvider>,
    desktop_override: Option<PathBuf>,
}

impl AuthStore {
    pub fn new(config_store: ConfigStore) -> Self {
        Self {
            config_store,
            key_provider: Arc::new(ElectronKeyProvider::new()),
            desktop_override: None,
        }
    }

    pub fn with_desktop_override(mut self, path: impl Into<PathBuf>) -> Self {
        self.desktop_override = Some(path.into());
        self
    }

    pub fn desktop_path(&self, variant: Variant) -> Result<PathBuf> {
        if let Some(path) = &self.desktop_override {
            return Ok(path.clone());
        }
        resolve_desktop_auth_path(variant)
    }

    /// A cache can supplement a confirmed desktop account, never establish one.
    pub async fn load_effective(&self, variant: Variant) -> Result<(Credential, &'static str)> {
        let desktop_path = self.desktop_path(variant)?;
        let desktop = read_desktop_auth_file(&desktop_path, variant, &self.key_provider).await?;
        if let Some(cache) = self.read_token_cache(variant)
            && same_account(&desktop, &cache)
            && cache.expires_at_ms > desktop.expires_at_ms
        {
            return Ok((cache, "bridge-cache"));
        }
        Ok((desktop, "desktop-readonly"))
    }

    /// Persists a refreshed credential to the bridge-owned `0600` cache file.
    /// Never touches WorkBuddy's own desktop auth files.
    pub fn save_refreshed_cache(&self, variant: Variant, credential: &Credential) -> Result<()> {
        let cache_path = self.config_store.token_cache_path(variant);
        let bytes = serde_json::to_vec_pretty(credential)?;
        write_secret_file(&cache_path, &bytes)
    }

    fn read_token_cache(&self, variant: Variant) -> Option<Credential> {
        let cache_path = self.config_store.token_cache_path(variant);
        let raw = fs::read_to_string(cache_path).ok()?;
        let cred: Credential = serde_json::from_str(&raw).ok()?;
        if cred.access_token.trim().is_empty() {
            return None;
        }
        Some(cred)
    }
}

fn same_account(current: &Credential, cached: &Credential) -> bool {
    current.uid.as_ref().is_some_and(|uid| !uid.trim().is_empty())
        && current.uid == cached.uid
        && current.enterprise_id == cached.enterprise_id
}

#[cfg(test)]
mod account_scope_tests {
    use super::*;

    #[tokio::test]
    async fn absent_desktop_account_does_not_reuse_yesterdays_cached_identity() {
        let dir = tempfile::tempdir().unwrap();
        let store = AuthStore::new(ConfigStore::with_dir(dir.path()))
            .with_desktop_override(dir.path().join("absent"));
        let previous = Credential {
            access_token: "synthetic-only".into(),
            refresh_token: None,
            expires_at_ms: now_unix_ms() + 60000,
            refresh_expires_at_ms: None,
            domain: None,
            uid: Some("old".into()),
            enterprise_id: None,
            nickname: None,
        };
        let mut switched = previous.clone();
        assert!(same_account(&switched, &previous));
        switched.enterprise_id = Some("different".into());
        assert!(!same_account(&switched, &previous));
        switched.uid = None;
        assert!(!same_account(&switched, &switched));
        store.save_refreshed_cache(Variant::Cn, &previous).unwrap();
        assert!(store.load_effective(Variant::Cn).await.is_err());
    }
}
