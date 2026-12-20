// Offline release verification using the same minisign verifier as tauri-plugin-updater.
use base64::{Engine, engine::general_purpose::STANDARD};
use minisign_verify::{PublicKey, Signature};
use serde_json::Value;
use std::{env, fs, path::Path};

fn check_comment(comment: &str, version: &str, file: &str) -> Result<(), &'static str> {
    let fields: Vec<_> = comment.split('\t').collect();
    let versions: Vec<_> = fields
        .iter()
        .filter_map(|s| s.strip_prefix("version:"))
        .collect();
    let files: Vec<_> = fields
        .iter()
        .filter_map(|s| s.strip_prefix("file:"))
        .collect();
    if versions.len() != 1 || versions[0].trim_start_matches('v') != version {
        return Err("missing or mismatched signed version");
    }
    if files != [file] {
        return Err("missing or mismatched signed file");
    }
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.len() < 5 || (args.len() - 2) % 3 != 0 {
        return Err(
            "usage: verify_update TAURI_CONFIG VERSION (ARTIFACT SIGNATURE ORIGINAL_NAME)+".into(),
        );
    }
    let config: Value = serde_json::from_slice(&fs::read(&args[0])?)?;
    let updater = &config["plugins"]["updater"];
    if updater["requireSignedVersion"].as_bool() != Some(true) {
        return Err("signed update version must be required".into());
    }
    let encoded_key = updater["pubkey"]
        .as_str()
        .ok_or("missing updater public key")?;
    let public_key = PublicKey::decode(&String::from_utf8(STANDARD.decode(encoded_key.trim())?)?)?;
    let version = &args[1];
    for pair in args[2..].chunks_exact(3) {
        let artifact = Path::new(&pair[0]);
        let mut data = fs::read(artifact)?;
        if data.is_empty() {
            return Err("empty signed artifact".into());
        }
        let signature_text = fs::read_to_string(&pair[1])?;
        let signature =
            Signature::decode(&String::from_utf8(STANDARD.decode(signature_text.trim())?)?)?;
        public_key.verify(&data, &signature, true)?;
        check_comment(signature.trusted_comment(), version, &pair[2])?;
        // Exercise tamper rejection using the actual signed bytes, without writing a modified file.
        data[0] ^= 1;
        if public_key.verify(&data, &signature, true).is_ok() {
            return Err("modified signed artifact was accepted".into());
        }
        // Version binding is validated only after the trusted comment has been authenticated.
        if check_comment(signature.trusted_comment(), "0.0.0-invalid", &pair[2]).is_ok() {
            return Err("mismatched version was accepted".into());
        }
        println!(
            "PASS signature, signed version, file binding and tamper rejection: {}",
            artifact.file_name().unwrap().to_string_lossy()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::check_comment;

    #[test]
    fn requires_unambiguous_version_and_filename() {
        let correct = "timestamp:1\tfile:LoopBuddy.app.tar.gz\tversion:0.1.1";
        assert!(check_comment(correct, "0.1.1", "LoopBuddy.app.tar.gz").is_ok());
        assert!(check_comment(correct, "0.1.2", "LoopBuddy.app.tar.gz").is_err());
        assert!(check_comment(correct, "0.1.1", "wrong.exe").is_err());
        assert!(
            check_comment("file:LoopBuddy.app.tar.gz", "0.1.1", "LoopBuddy.app.tar.gz").is_err()
        );
        assert!(
            check_comment(
                &format!("{correct}\tversion:0.1.2"),
                "0.1.1",
                "LoopBuddy.app.tar.gz"
            )
            .is_err()
        );
    }
}
