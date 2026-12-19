use aes_gcm::{
    Aes256Gcm, KeyInit, Nonce,
    aead::{Aead, Payload},
};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STD};
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;
use tokio::process::Command;
use tokio::sync::Mutex;

use crate::config::Variant;
use crate::error::{BridgeError, Result};

const EXPECTED_SUITE: u32 = 1;
const ENVELOPE_MARKER: &str = "$wbEncrypted";
const KEY_HELPER_TIMEOUT: Duration = Duration::from_secs(10);
const ELECTRON_KEY_SCRIPT: &str =
    r#"process.stdout.write(String(process._linkedBinding("electron_browser_workbuddy_storage").loggerGet()))"#;

/// Parsed representation of a token field inside `workbuddy-desktop*.info`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthField {
    Plain(String),
    Encrypted(EncryptedEnvelope),
}

/// Decoded WorkBuddy ≥ 5.6 AES-256-GCM at-rest envelope.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EncryptedEnvelope {
    pub suite: u32,
    pub key_id: String,
    pub nonce: String,
    pub auth_tag: String,
    pub ciphertext: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ElectronSecretPayload {
    version: u32,
    at_rest_secret_key: String,
}

/// Classifies a JSON token field as either plaintext (`< 5.6`) or an encrypted envelope (`>= 5.6`).
pub fn classify_auth_field(value: &Value, field_name: &str) -> Result<Option<AuthField>> {
    match value {
        Value::Null => Ok(None),
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                Ok(Some(AuthField::Plain(trimmed.to_string())))
            }
        }
        Value::Object(map) => {
            let marker = map.get(ENVELOPE_MARKER).and_then(Value::as_u64);
            if marker != Some(1) {
                return Err(BridgeError::AuthInvalid(format!(
                    "field '{field_name}' is an object without valid {ENVELOPE_MARKER}=1 marker"
                )));
            }
            let envelope_b64 = map
                .get("envelope")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    BridgeError::AuthInvalid(format!(
                        "encrypted field '{field_name}' missing string 'envelope'"
                    ))
                })?;

            let envelope_bytes = BASE64_STD.decode(envelope_b64.trim()).map_err(|err| {
                BridgeError::Crypto(format!(
                    "invalid base64 envelope for '{field_name}': {err}"
                ))
            })?;
            let envelope: EncryptedEnvelope =
                serde_json::from_slice(&envelope_bytes).map_err(|err| {
                    BridgeError::Crypto(format!(
                        "invalid JSON inside envelope for '{field_name}': {err}"
                    ))
                })?;
            Ok(Some(AuthField::Encrypted(envelope)))
        }
        _ => Err(BridgeError::AuthInvalid(format!(
            "field '{field_name}' has unexpected JSON type"
        ))),
    }
}

/// Builds the exact authenticated additional data (AAD) byte sequence used by WorkBuddy ≥ 5.6.
///
/// Layout:
/// 1. `b"WB-AAD\0"` (7 bytes)
/// 2. `[1u8]`
/// 3. u32-BE length-prefixed `"WBEV1"`
/// 4. u32-BE length-prefixed `"sym-v1"`
/// 5. `suite` as u32-BE (`1`)
/// 6. u32-BE length-prefixed `key_id`
/// 7. `[2u8, 0u8, 0u8]`
pub fn build_authenticated_context_aad(key_id: &str, suite: u32) -> Vec<u8> {
    let mut aad = Vec::with_capacity(64 + key_id.len());
    aad.extend_from_slice(b"WB-AAD\0");
    aad.push(1u8);
    push_len_prefixed(&mut aad, b"WBEV1");
    push_len_prefixed(&mut aad, b"sym-v1");
    aad.extend_from_slice(&suite.to_be_bytes());
    push_len_prefixed(&mut aad, key_id.as_bytes());
    aad.extend_from_slice(&[2u8, 0u8, 0u8]);
    aad
}

fn push_len_prefixed(buf: &mut Vec<u8>, slice: &[u8]) {
    let len = u32::try_from(slice.len()).expect("AAD segment fits in u32");
    buf.extend_from_slice(&len.to_be_bytes());
    buf.extend_from_slice(slice);
}

/// Derives the 32-byte AES-256-GCM protector key and 16-hex-char `key_id` from
/// WorkBuddy's `atRestSecretKey` base64 string.
///
/// Note: per WorkBuddy's storage format, the SHA-256 input is the **UTF-8 bytes of the base64
/// string itself**, NOT the decoded raw 32 bytes (though we still validate that the base64 string
/// decodes to 32 non-all-zero bytes).
pub fn derive_protector_key(at_rest_secret_key_b64: &str) -> Result<([u8; 32], String)> {
    let trimmed = at_rest_secret_key_b64.trim();
    let decoded = BASE64_STD.decode(trimmed).map_err(|err| {
        BridgeError::Crypto(format!("atRestSecretKey is not valid base64: {err}"))
    })?;
    if decoded.len() != 32 || decoded.iter().all(|&b| b == 0) {
        return Err(BridgeError::Crypto(
            "atRestSecretKey must decode to 32 non-zero bytes".to_string(),
        ));
    }

    let protector_key: [u8; 32] = Sha256::digest(trimmed.as_bytes()).into();
    let key_id_hash = Sha256::digest(protector_key);
    let key_id = hex::encode(key_id_hash)[..16].to_string();
    Ok((protector_key, key_id))
}

/// Decrypts a WorkBuddy ≥ 5.6 AES-256-GCM envelope using the derived `protector_key`.
pub fn decrypt_envelope(
    envelope: &EncryptedEnvelope,
    protector_key: &[u8; 32],
    expected_key_id: &str,
) -> Result<String> {
    if envelope.suite != EXPECTED_SUITE {
        return Err(BridgeError::Crypto(format!(
            "unsupported envelope suite {} (expected {EXPECTED_SUITE})",
            envelope.suite
        )));
    }
    if envelope.key_id != expected_key_id {
        return Err(BridgeError::Crypto(format!(
            "envelope keyId '{}' does not match derived keyId '{expected_key_id}'",
            envelope.key_id
        )));
    }

    let nonce_bytes = BASE64_STD
        .decode(envelope.nonce.trim())
        .map_err(|err| BridgeError::Crypto(format!("invalid envelope nonce base64: {err}")))?;
    if nonce_bytes.len() != 12 {
        return Err(BridgeError::Crypto(format!(
            "invalid AES-GCM nonce length {} (expected 12)",
            nonce_bytes.len()
        )));
    }

    let auth_tag_bytes = BASE64_STD
        .decode(envelope.auth_tag.trim())
        .map_err(|err| BridgeError::Crypto(format!("invalid envelope authTag base64: {err}")))?;
    if auth_tag_bytes.len() != 16 {
        return Err(BridgeError::Crypto(format!(
            "invalid AES-GCM authTag length {} (expected 16)",
            auth_tag_bytes.len()
        )));
    }

    let ciphertext_bytes = BASE64_STD
        .decode(envelope.ciphertext.trim())
        .map_err(|err| BridgeError::Crypto(format!("invalid envelope ciphertext base64: {err}")))?;

    let mut combined = Vec::with_capacity(ciphertext_bytes.len() + auth_tag_bytes.len());
    combined.extend_from_slice(&ciphertext_bytes);
    combined.extend_from_slice(&auth_tag_bytes);

    let aad = build_authenticated_context_aad(&envelope.key_id, envelope.suite);
    let cipher = Aes256Gcm::new_from_slice(protector_key)
        .map_err(|err| BridgeError::Crypto(format!("failed to initialize AES-256-GCM: {err}")))?;

    let plaintext = cipher
        .decrypt(
            Nonce::from_slice(&nonce_bytes),
            Payload {
                msg: &combined,
                aad: &aad,
            },
        )
        .map_err(|_| {
            BridgeError::Crypto("AES-256-GCM decryption failed (tag mismatch or wrong key)".into())
        })?;

    String::from_utf8(plaintext)
        .map_err(|err| BridgeError::Crypto(format!("decrypted token is not valid UTF-8: {err}")))
}

/// Fetches and caches WorkBuddy's at-rest protector key in memory via WorkBuddy's own Electron binary.
///
/// The key is NEVER written to disk and NEVER logged.
#[derive(Debug, Default)]
pub struct ElectronKeyProvider {
    cache: Mutex<HashMap<String, [u8; 32]>>,
}

impl ElectronKeyProvider {
    pub fn new() -> Self {
        Self {
            cache: Mutex::new(HashMap::new()),
        }
    }

    /// Resolves an `AuthField` to its plaintext token string, fetching the protector key lazily
    /// only when an encrypted envelope is encountered.
    pub async fn open_field(&self, field: AuthField, variant: Variant) -> Result<String> {
        match field {
            AuthField::Plain(text) => Ok(text),
            AuthField::Encrypted(envelope) => {
                let key = self.get_key_for_id(&envelope.key_id, variant).await?;
                decrypt_envelope(&envelope, &key, &envelope.key_id)
            }
        }
    }

    /// Single-flight cache lookup + lazy Electron helper invocation.
    async fn get_key_for_id(&self, wanted_key_id: &str, variant: Variant) -> Result<[u8; 32]> {
        let mut guard = self.cache.lock().await;
        if let Some(cached) = guard.get(wanted_key_id) {
            return Ok(*cached);
        }

        let electron_bin = locate_electron_binary(variant).await?;
        let (protector_key, derived_key_id) = invoke_electron_key_helper(&electron_bin).await?;
        guard.insert(derived_key_id.clone(), protector_key);

        if derived_key_id != wanted_key_id {
            return Err(BridgeError::Crypto(format!(
                "WorkBuddy Electron helper returned keyId '{derived_key_id}', expected '{wanted_key_id}'"
            )));
        }
        Ok(protector_key)
    }
}

async fn locate_electron_binary(variant: Variant) -> Result<PathBuf> {
    if let Ok(env_bin) = std::env::var("WORKBUDDY_ELECTRON_BIN") {
        let path = PathBuf::from(env_bin.trim());
        if path.is_file() {
            return Ok(path);
        }
    }

    let mut candidates = Vec::new();
    let preferred = [variant, other_variant(variant)];

    #[cfg(target_os = "macos")]
    for v in preferred {
        let app_name = v.app_bundle_name();
        candidates.push(PathBuf::from("/Applications").join(app_name).join("Contents/MacOS/Electron"));
        if let Some(home) = dirs::home_dir() {
            candidates.push(
                home.join("Applications")
                    .join(app_name)
                    .join("Contents/MacOS/Electron"),
            );
        }
    }

    #[cfg(target_os = "windows")]
    for v in preferred {
        let exe = match v {
            Variant::Cn => "WorkBuddy.exe",
            Variant::Global => "WorkBuddy AI.exe",
        };
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            candidates.push(PathBuf::from(&local).join("Programs").join("WorkBuddy").join(exe));
        }
        if let Ok(pf) = std::env::var("ProgramFiles") {
            candidates.push(PathBuf::from(&pf).join("WorkBuddy").join(exe));
        }
    }

    #[cfg(target_os = "linux")]
    for v in preferred {
        let bin = match v {
            Variant::Cn => "workbuddy",
            Variant::Global => "workbuddy-ai",
        };
        candidates.push(PathBuf::from("/usr/bin").join(bin));
        candidates.push(PathBuf::from("/opt/WorkBuddy").join(bin));
        if let Some(home) = dirs::home_dir() {
            candidates.push(home.join(".local/bin").join(bin));
        }
    }

    for candidate in candidates {
        if candidate.is_file() {
            return Ok(candidate);
        }
    }

    // Fallback: Spotlight bundle lookup on macOS.
    #[cfg(target_os = "macos")]
    {
        if let Ok(output) = tokio::time::timeout(
            Duration::from_secs(5),
            Command::new("/usr/bin/mdfind")
                .arg("kMDItemCFBundleIdentifier == 'com.tencent.workbuddy.mac'")
                .output(),
        )
        .await
            && let Ok(output) = output
            && output.status.success()
        {
            let stdout = String::from_utf8_lossy(&output.stdout);
            for line in stdout.lines() {
                let candidate = PathBuf::from(line.trim()).join("Contents/MacOS/Electron");
                if candidate.is_file() {
                    return Ok(candidate);
                }
            }
        }
    }

    Err(BridgeError::Crypto(
        "could not locate WorkBuddy Electron binary (install WorkBuddy.app or set WORKBUDDY_ELECTRON_BIN)".to_string(),
    ))
}

const fn other_variant(variant: Variant) -> Variant {
    match variant {
        Variant::Cn => Variant::Global,
        Variant::Global => Variant::Cn,
    }
}

async fn invoke_electron_key_helper(electron_bin: &PathBuf) -> Result<([u8; 32], String)> {
    let output = tokio::time::timeout(
        KEY_HELPER_TIMEOUT,
        Command::new(electron_bin)
            .env("ELECTRON_RUN_AS_NODE", "1")
            .args(["-e", ELECTRON_KEY_SCRIPT])
            .output(),
    )
    .await
    .map_err(|_| BridgeError::Crypto("WorkBuddy Electron key helper timed out".to_string()))?
    .map_err(|err| {
        BridgeError::Crypto(format!(
            "failed to spawn WorkBuddy Electron key helper at {}: {err}",
            electron_bin.display()
        ))
    })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(BridgeError::Crypto(format!(
            "WorkBuddy Electron key helper exited with {}: {}",
            output.status,
            stderr.trim()
        )));
    }

    let stdout = String::from_utf8(output.stdout).map_err(|err| {
        BridgeError::Crypto(format!("key helper output is not valid UTF-8: {err}"))
    })?;
    let payload: ElectronSecretPayload = serde_json::from_str(stdout.trim()).map_err(|err| {
        BridgeError::Crypto(format!("failed to parse key helper JSON output: {err}"))
    })?;
    if payload.version != 1 {
        return Err(BridgeError::Crypto(format!(
            "unsupported at-rest key payload version {}",
            payload.version
        )));
    }

    derive_protector_key(&payload.at_rest_secret_key)
}
