use serde::Deserialize;
use std::fs;
use std::path::{Path, PathBuf};

use crate::config::Variant;

/// Shared CLI User-Agent used for token refresh, CN `/v3/config`, and CN promo endpoints.
pub const CLI_USER_AGENT: &str = "CLI/2.63.2 CodeBuddy/2.63.2";

/// Resolved WorkBuddy desktop bundle version metadata used to construct upstream User-Agent headers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientIdentity {
    pub variant: Variant,
    pub app_version: String,
    pub cli_version: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CliPackageJson {
    version: Option<String>,
    #[serde(rename = "publishConfig")]
    publish_config: Option<PublishConfig>,
}

#[derive(Debug, Deserialize)]
struct PublishConfig {
    #[serde(rename = "customPackage")]
    custom_package: Option<CustomPackage>,
}

#[derive(Debug, Deserialize)]
struct CustomPackage {
    version: Option<String>,
}

impl ClientIdentity {
    /// Detects the installed WorkBuddy macOS `.app` version and optional bundled CLI version.
    /// Falls back cleanly to known-good version defaults if the bundle is absent.
    pub fn detect(variant: Variant) -> Self {
        if let Some(bundle_dir) = find_app_bundle(variant) {
            let app_version = read_bundle_version(&bundle_dir)
                .unwrap_or_else(|| variant.fallback_app_version().to_string());
            let cli_version = read_bundled_cli_version(&bundle_dir);
            return Self {
                variant,
                app_version,
                cli_version,
            };
        }

        Self {
            variant,
            app_version: variant.fallback_app_version().to_string(),
            cli_version: None,
        }
    }

    /// `User-Agent` header for `POST /v2/chat/completions`.
    ///
    /// Format: `WorkBuddy/<v> <product>/<v>[ CLI/<cli>]`
    pub fn chat_user_agent(&self) -> String {
        let base = format!(
            "WorkBuddy/{} {}/{}",
            self.app_version,
            self.variant.product_name(),
            self.app_version
        );
        match &self.cli_version {
            Some(cli) => format!("{base} CLI/{cli}"),
            None => base,
        }
    }

    /// `User-Agent` header for `GET /v3/config`.
    ///
    /// Important: Global requires `WorkBuddyAI/<v>` with **NO space**; `WorkBuddy AI/<v>` is
    /// rejected by the international backend with HTTP 400 / code 12403.
    pub fn config_user_agent(&self, is_global_region: bool) -> String {
        if is_global_region {
            format!("WorkBuddyAI/{}", self.app_version)
        } else {
            CLI_USER_AGENT.to_string()
        }
    }
}

fn find_app_bundle(variant: Variant) -> Option<PathBuf> {
    let app_name = variant.app_bundle_name();
    let system_bundle = PathBuf::from("/Applications").join(app_name);
    if system_bundle.is_dir() {
        return Some(system_bundle);
    }
    if let Some(home) = dirs::home_dir() {
        let user_bundle = home.join("Applications").join(app_name);
        if user_bundle.is_dir() {
            return Some(user_bundle);
        }
    }
    None
}

fn read_bundle_version(bundle_dir: &Path) -> Option<String> {
    let plist_path = bundle_dir.join("Contents/Info.plist");
    let value = plist::Value::from_file(&plist_path).ok()?;
    let dict = value.as_dictionary()?;
    let version = dict.get("CFBundleShortVersionString")?.as_string()?.trim();
    if is_valid_version(version) {
        Some(version.to_string())
    } else {
        None
    }
}

fn read_bundled_cli_version(bundle_dir: &Path) -> Option<String> {
    let pkg_path = bundle_dir.join("Contents/Resources/app.asar.unpacked/cli/package.json");
    let raw = fs::read_to_string(pkg_path).ok()?;
    let parsed: CliPackageJson = serde_json::from_str(&raw).ok()?;

    if let Some(v) = parsed.version.as_deref().map(str::trim)
        && is_valid_version(v)
        && v != "0.0.0"
    {
        return Some(v.to_string());
    }

    parsed
        .publish_config
        .and_then(|pc| pc.custom_package)
        .and_then(|cp| cp.version)
        .map(|v| v.trim().to_string())
        .filter(|v| is_valid_version(v) && v != "0.0.0")
}

fn is_valid_version(v: &str) -> bool {
    !v.is_empty()
        && v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'))
}
