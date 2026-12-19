use clap::{Parser, Subcommand};
use std::str::FromStr;
use tracing_subscriber::EnvFilter;
use loopbuddy_core::BridgeManager;
use loopbuddy_core::config::{Variant, redact_secret};

#[derive(Parser, Debug)]
#[command(
    name = "loopbuddy-cli",
    version,
    about = "Local loopback OpenAI-compatible bridge for WorkBuddy"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Show current bridge configuration, redacted API key, and local WorkBuddy account status
    Status {
        /// Output machine-readable JSON (API key is always redacted)
        #[arg(long)]
        json: bool,
    },
    /// Fetch available models from WorkBuddy upstream
    Models {
        /// Override edition: cn or global
        #[arg(long)]
        variant: Option<String>,
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Fetch remaining credits / quota from WorkBuddy upstream
    Quota {
        /// Override edition: cn or global
        #[arg(long)]
        variant: Option<String>,
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Run the loopback OpenAI-compatible HTTP server in the foreground
    Serve {
        /// Override listen port on 127.0.0.1
        #[arg(long)]
        port: Option<u16>,
        /// Override edition: cn or global
        #[arg(long)]
        variant: Option<String>,
    },
    /// Rotate the local Bearer API key stored in ~/.config/loopbuddy/config.json
    RotateKey,
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_target(false)
        .init();

    if let Err(err) = run().await {
        eprintln!("error: {err}");
        std::process::exit(1);
    }
}

async fn run() -> loopbuddy_core::error::Result<()> {
    let cli = Cli::parse();
    let manager = BridgeManager::init_default()?;

    match cli.command { 
        Commands::Status { json } => {
            let snap = manager.snapshot().await;
            let redacted_key = redact_secret(&snap.api_key);
            if json {
                let payload = serde_json::json!({
                    "running": snap.running,
                    "variant": snap.variant,
                    "port": snap.port,
                    "base_url": snap.base_url,
                    "api_key_preview": redacted_key,
                    "auto_start": snap.auto_start,
                    "metrics": snap.metrics,
                    "account": snap.account,
                    "account_error": snap.account_error,
                });
                println!("{}", serde_json::to_string_pretty(&payload).unwrap());
            } else {
                println!("LoopBuddy Status");
                println!("  Edition     : {}", snap.variant);
                println!("  Base URL    : {}", snap.base_url);
                println!("  API Key     : {} (stored in ~/.config/loopbuddy/config.json)", redacted_key);
                match snap.account {
                    Some(acc) => {
                        let name = acc.nickname.as_deref().unwrap_or("-");
                        let uid = acc.uid.as_deref().unwrap_or("-");
                        println!(
                            "  Account     : {} (uid={}, region={}, source={}, expired={})",
                            name, uid, acc.region, acc.source, acc.is_expired
                        );
                    }
                    None => {
                        println!(
                            "  Account     : unavailable ({})",
                            snap.account_error.as_deref().unwrap_or("unknown error")
                        );
                    }
                }
            }
        }
        Commands::Models { variant, json } => {
            let target_variant = match variant {
                Some(raw) => Variant::from_str(&raw)?,
                None => manager.config().await.variant,
            };
            let models = manager.client().fetch_models(target_variant).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&models).unwrap());
            } else {
                println!("Models ({}, total {}):", target_variant, models.len());
                for m in &models {
                    let vendor = m.vendor.as_deref().unwrap_or("-");
                    let rate = match (m.effective_rate, m.rate) {
                        (Some(eff), Some(base)) if m.discount_active && (eff - base).abs() > 1e-9 => {
                            format!("{eff:.2}x (原价 {base:.2}x)")
                        }
                        (Some(eff), _) => format!("{eff:.2}x"),
                        _ => "-".to_string(),
                    };
                    let badges = if m.badges.is_empty() {
                        String::new()
                    } else {
                        let labels: Vec<&str> =
                            m.badges.iter().map(|b| b.label.as_str()).collect();
                        format!(" [{}]", labels.join(", "))
                    };
                    println!("  - {:24} | {:10} | {:18}{}", m.id, vendor, rate, badges);
                }
            }
        }
        Commands::Quota { variant, json } => {
            let target_variant = match variant {
                Some(raw) => Variant::from_str(&raw)?,
                None => manager.config().await.variant,
            };
            let credits = manager.client().fetch_credits(target_variant).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&credits).unwrap());
            } else {
                println!("Quota ({}, mode={}):", target_variant, credits.mode);
                if credits.unlimited {
                    println!("  Remaining   : Unlimited");
                } else {
                    let rem = credits
                        .remaining
                        .map(|v| format!("{v:.2}"))
                        .unwrap_or_else(|| "-".into());
                    let tot = credits
                        .total
                        .map(|v| format!("{v:.2}"))
                        .unwrap_or_else(|| "-".into());
                    println!("  Remaining   : {rem} / {tot} {}", credits.unit);
                }
                if let Some(reset) = &credits.reset_time {
                    println!("  Reset Time  : {reset}");
                }
                for pkg in &credits.packages {
                    let exp = pkg.expires_at.as_deref().unwrap_or("-");
                    println!(
                        "  Package     : {} — {:.2} / {:.2} (expires: {})",
                        pkg.name, pkg.remaining, pkg.total, exp
                    );
                }
            }
        }
        Commands::Serve { port, variant } => {
            if let Some(raw_variant) = variant {
                let parsed = Variant::from_str(&raw_variant)?;
                manager.set_variant(parsed).await?;
            }
            if let Some(p) = port {
                manager.set_port(p).await?;
            }
            let bound_port = manager.start_server().await?;
            let cfg = manager.config().await;
            println!("LoopBuddy listening on http://127.0.0.1:{bound_port}/v1");
            println!("  Edition     : {}", cfg.variant);
            println!(
                "  Bearer Key  : {} (read full key from ~/.config/loopbuddy/config.json)",
                redact_secret(&cfg.api_key)
            );
            println!("Press Ctrl+C to stop.");

            tokio::signal::ctrl_c().await?;
            println!("\nShutting down...");
            manager.stop_server().await?;
        }
        Commands::RotateKey => {
            let cfg = manager.rotate_api_key().await?;
            println!(
                "Rotated local API key -> {} (saved to ~/.config/loopbuddy/config.json)",
                redact_secret(&cfg.api_key)
            );
        }
    }

    Ok(())
}
