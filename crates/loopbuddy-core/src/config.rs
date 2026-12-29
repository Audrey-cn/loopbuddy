use rand::{RngCore, rngs::OsRng};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use crate::error::{BridgeError, Result};

/// Default loopback port for the local OpenAI-compatible bridge.
pub const DEFAULT_PORT: u16 = 18766;

/// Supported WorkBuddy desktop editions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Variant {
    /// Mainland China edition (`WorkBuddy.app` -> `workbuddy-desktop.info`).
    #[default]
    Cn,
    /// International edition (`WorkBuddy AI.app` -> `workbuddy-desktop-ai.info`).
    Global,
}

impl Variant {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cn => "cn",
            Self::Global => "global",
        }
    }

    /// Filename inside `CodeBuddyExtension/Data/Public/auth/`.
    pub const fn desktop_filename(self) -> &'static str {
        match self {
            Self::Cn => "workbuddy-desktop.info",
            Self::Global => "workbuddy-desktop-ai.info",
        }
    }

    /// Environment variable allowing a user to override the desktop auth file path.
    pub const fn auth_env_var(self) -> &'static str {
        match self {
            Self::Cn => "WORKBUDDY_AUTH_FILE",
            Self::Global => "WORKBUDDY_AI_AUTH_FILE",
        }
    }

    /// macOS `.app` bundle name.
    pub const fn app_bundle_name(self) -> &'static str {
        match self {
            Self::Cn => "WorkBuddy.app",
            Self::Global => "WorkBuddy AI.app",
        }
    }

    /// Product display name used inside the chat `User-Agent` header.
    pub const fn product_name(self) -> &'static str {
        match self {
            Self::Cn => "WorkBuddy",
            Self::Global => "WorkBuddy AI",
        }
    }

    /// Fallback app version when the `.app` bundle cannot be inspected.
    pub const fn fallback_app_version(self) -> &'static str {
        match self {
            Self::Cn => "5.5.6",
            Self::Global => "5.5.2",
        }
    }

    /// Filename for the bridge-owned refreshed token cache (`0600`).
    pub const fn token_cache_filename(self) -> &'static str {
        match self {
            Self::Cn => "token-cache-cn.json",
            Self::Global => "token-cache-global.json",
        }
    }
}

impl fmt::Display for Variant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Variant {
    type Err = BridgeError;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "cn" | "china" | "workbuddy" => Ok(Self::Cn),
            "global" | "intl" | "international" | "ai" | "workbuddy-ai" => Ok(Self::Global),
            other => Err(BridgeError::BadRequest(format!(
                "unsupported variant '{other}'; expected 'cn' or 'global'"
            ))),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Preferences {
    pub tray_quota: bool,
    pub tray_service: bool,
    pub quota_only: bool,
    pub low_credit_threshold: u32,
    pub expiry_days: u16,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            tray_quota: false,
            tray_service: false,
            quota_only: false,
            low_credit_threshold: 100,
            expiry_days: 3,
        }
    }
}

/// Persistent bridge settings stored at `~/.config/loopbuddy/config.json` (`0600`).
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BridgeConfig {
    #[serde(default)]
    pub variant: Variant,
    #[serde(default = "default_port")]
    pub port: u16,
    // load_or_init generates and saves an absent key on first read.
    #[serde(default)]
    pub api_key: String,
    #[serde(default = "default_auto_start")]
    pub auto_start: bool,
    #[serde(default)]
    pub preferences: Preferences,
}

const fn default_port() -> u16 {
    DEFAULT_PORT
}

const fn default_auto_start() -> bool {
    true
}

impl Default for BridgeConfig {
    fn default() -> Self {
        Self {
            variant: Variant::Cn,
            port: DEFAULT_PORT,
            api_key: generate_api_key(),
            auto_start: true,
            preferences: Preferences::default(),
        }
    }
}

/// Custom `Debug` implementation that always redacts `api_key` so secrets never leak into logs.
impl fmt::Debug for BridgeConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BridgeConfig")
            .field("variant", &self.variant)
            .field("port", &self.port)
            .field("api_key", &redact_secret(&self.api_key))
            .field("auto_start", &self.auto_start)
            .finish()
    }
}

impl BridgeConfig {
    pub fn validate(&self) -> Result<()> {
        if self.port < 1024 {
            return Err(BridgeError::Config(format!(
                "port {} must be in the unprivileged range 1024..=65535",
                self.port
            )));
        }
        if self.api_key.trim().len() < 16 {
            return Err(BridgeError::Config(
                "local api_key must be at least 16 characters".to_string(),
            ));
        }
        Ok(())
    }

    pub fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}/v1", self.port)
    }
}

/// Generates a cryptographically secure local Bearer API key (`wb_<48 hex chars>`).
pub fn generate_api_key() -> String {
    let mut bytes = [0u8; 24];
    OsRng.fill_bytes(&mut bytes);
    format!("wb_{}", hex::encode(bytes))
}

/// Masks a secret token for safe logging or UI preview.
pub fn redact_secret(secret: &str) -> String {
    let chars: Vec<char> = secret.chars().collect();
    if chars.len() <= 10 {
        return "***".to_string();
    }
    let prefix: String = chars[..6].iter().collect();
    let suffix: String = chars[chars.len() - 4..].iter().collect();
    format!("{prefix}…{suffix}")
}

/// Manages `~/.config/loopbuddy/` (`config.json` and bridge-owned token caches).
#[derive(Debug, Clone)]
pub struct ConfigStore {
    dir: PathBuf,
}

impl ConfigStore {
    /// Uses `$LOOPBUDDY_CONFIG_DIR` if set, otherwise `~/.config/loopbuddy`.
    pub fn default_store() -> Result<Self> {
        if let Ok(custom) = std::env::var("LOOPBUDDY_CONFIG_DIR") {
            let trimmed = custom.trim();
            if !trimmed.is_empty() {
                return Ok(Self {
                    dir: PathBuf::from(trimmed),
                });
            }
        }
        let home = dirs::home_dir().ok_or_else(|| {
            BridgeError::Config("could not determine user home directory".to_string())
        })?;
        Ok(Self {
            dir: home.join(".config").join("loopbuddy"),
        })
    }

    /// Creates a store rooted at a custom directory (handy for unit tests).
    pub fn with_dir(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn config_path(&self) -> PathBuf {
        self.dir.join("config.json")
    }

    pub fn token_cache_path(&self, variant: Variant) -> PathBuf {
        self.dir.join(variant.token_cache_filename())
    }

    fn lock_settings(&self) -> Result<fs::File> {
        fs::create_dir_all(&self.dir)?;
        let lock = fs::File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.dir.join("config.lock"))?;
        lock.try_lock()
            .map_err(|_| BridgeError::Config("CONFIG_BUSY".into()))?;
        Ok(lock)
    }

    fn read_existing(&self) -> Result<Option<BridgeConfig>> {
        let path = self.config_path();
        match fs::read(&path) {
            Ok(raw) => serde_json::from_slice(&raw).map(Some).map_err(|err| {
                BridgeError::Config(format!("failed to parse {}: {err}", path.display()))
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Readers of a valid configuration need no write access. Re-read after
    /// obtaining the write lock to avoid competing first-run initializations.
    pub fn load_or_init(&self) -> Result<BridgeConfig> {
        if let Some(cfg) = self.read_existing()?
            && cfg.validate().is_ok()
        {
            return Ok(cfg);
        }
        let _lock = self.lock_settings()?;
        let mut cfg = self.read_existing()?.unwrap_or_default();
        if cfg.api_key.trim().len() < 16 {
            cfg.api_key = generate_api_key();
        }
        if cfg.port < 1024 {
            cfg.port = DEFAULT_PORT;
        }
        self.write_config(&cfg)?;
        Ok(cfg)
    }

    /// Reject a stale writer rather than replacing a newer key, port or preference.
    pub(crate) fn save_if_current(
        &self,
        expected: &BridgeConfig,
        next: &BridgeConfig,
    ) -> Result<()> {
        let _lock = self.lock_settings()?;
        if self.read_existing()?.as_ref() != Some(expected) {
            return Err(BridgeError::Config(
                "CONFIG_CHANGED · 配置已由其他进程更新，请重新启动 LoopBuddy".into(),
            ));
        }
        self.write_config(next)
    }

    /// Atomically writes `config.json` with owner-only `0600` permissions.
    pub fn save(&self, cfg: &BridgeConfig) -> Result<()> {
        let _lock = self.lock_settings()?;
        self.write_config(cfg)
    }

    fn write_config(&self, cfg: &BridgeConfig) -> Result<()> {
        cfg.validate()?;
        let data = serde_json::to_vec_pretty(cfg)?;
        write_secret_file(&self.config_path(), &data)
    }

    /// Rotates the local Bearer API key and persists the updated config atomically.
    pub fn rotate_api_key(&self, cfg: &mut BridgeConfig) -> Result<String> {
        let mut next = cfg.clone();
        next.api_key = generate_api_key();
        self.save_if_current(cfg, &next)?;
        *cfg = next;
        Ok(cfg.api_key.clone())
    }
}

/// Atomically writes sensitive bytes to `path` with `0600` file permissions (and `0700` parent dir).
pub fn write_secret_file(path: &Path, content: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| BridgeError::Config(format!("invalid file path: {}", path.display())))?;
    fs::create_dir_all(parent)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
    }

    let mut suffix = [0u8; 8];
    OsRng.fill_bytes(&mut suffix);
    let tmp_name = format!(
        ".{}.{}.tmp",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("secret"),
        hex::encode(suffix)
    );
    let tmp_path = parent.join(tmp_name);

    let write_result = (|| -> std::io::Result<()> {
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp_path)?;
        file.write_all(content)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_result {
        let _ = fs::remove_file(&tmp_path);
        return Err(err.into());
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600));
    }

    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err.into());
    }

    Ok(())
}
