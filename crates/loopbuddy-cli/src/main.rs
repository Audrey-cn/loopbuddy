use clap::{Parser, Subcommand};
use loopbuddy_core::BridgeManager;
use loopbuddy_core::config::{ConfigStore, Variant, redact_secret};
use loopbuddy_core::diagnostics::{Probe, probe};
use std::str::FromStr;
use tracing_subscriber::EnvFilter;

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
        /// Check this port instead of the configured default.
        #[arg(long)]
        port: Option<u16>,
        /// Output machine-readable JSON (API key is always redacted)
        #[arg(long)]
        json: bool,
    },
    /// Local checks only. Exit 2 for warnings or errors, 1 on initialization failure.
    Doctor {
        #[arg(long)]
        port: Option<u16>,
        #[arg(long)]
        json: bool,
    },
    /// Summarize chat outcomes and known tokens for this local calendar day.
    Usage {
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
        /// Use an unauthenticated OpenAI-compatible SSE server at 127.0.0.1:PORT/v1 for this run only.
        #[arg(long, conflicts_with="variant", value_parser=clap::value_parser!(u16).range(1024..))]
        local_model_port: Option<u16>,
    },
    /// Rotate the stored local API key. Restart existing listeners to apply it.
    RotateKey,
}

#[tokio::main]
async fn main() -> std::process::ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .with_target(false)
        .init();

    match run().await {
        Ok(code) => std::process::ExitCode::from(code),
        Err(err) => {
            eprintln!("error: {err}");
            std::process::ExitCode::FAILURE
        }
    }
}

async fn run() -> loopbuddy_core::error::Result<u8> {
    let cli = Cli::parse();
    let store = ConfigStore::default_store()?;
    let file = store.config_path();
    let init = match &cli.command {
        Commands::Serve {
            port,
            local_model_port: Some(model_port),
            ..
        } => BridgeManager::init_for_local_model(store, *port, *model_port),
        Commands::Serve { port, variant, .. } => BridgeManager::init_for_run(
            store,
            *port,
            variant.as_deref().map(Variant::from_str).transpose()?,
        ),
        _ => BridgeManager::init_with_store(store),
    };
    let manager = match init {
        Ok(manager) => manager,
        Err(err) if matches!(cli.command, Commands::Doctor { json: true, .. }) => {
            println!(
                "{}",
                serde_json::to_string(
                    &loopbuddy_core::diagnostics::Report::initialization_failed()
                )?
            );
            return Err(err);
        }
        Err(err) => return Err(err),
    };
    match cli.command {
        Commands::Doctor { json, port } => {
            let report = manager.doctor(port).await;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!("LoopBuddy · 本机自检（不调用模型）");
                for check in report.checks {
                    println!("  [{}] {} · {}", check.status, check.label, check.detail);
                    if let Some(next) = check.action {
                        println!("       {next}");
                    }
                }
            }
            if !report.ok {
                return Ok(2);
            }
        }
        Commands::Usage { json } => {
            let day = manager.store().usage()?;
            if json {
                println!("{}", serde_json::to_string_pretty(&day)?);
            } else {
                println!("LoopBuddy · {} · 本机对话", day.date);
                if day.incomplete {
                    println!("  今日统计不完整，仅含已保存的用量");
                }
                println!(
                    "  共 {} 次 · 完成 {} · 失败 {} · 取消 {}",
                    day.requests, day.completed, day.failed, day.cancelled
                );
                let known = if day.requests > 0 && day.unknown_usage == day.requests {
                    "—".to_owned()
                } else {
                    day.known_tokens.to_string()
                };
                println!("  已知 {known} tokens · {} 次用量未知", day.unknown_usage);
            }
        }
        Commands::Status { json, port } => {
            let cfg = manager.config().await;
            let port = port.unwrap_or(cfg.port);
            let observed = probe(port).await;
            let state = observed.label();
            let (running, variant, version, metrics, local_model_port) = match observed {
                Probe::Online(live, version) => (
                    Some(true),
                    live.variant,
                    Some(version),
                    Some(live.metrics),
                    live.local_model_port,
                ),
                Probe::Unknown => (None, cfg.variant, None, None, None),
                _ => (Some(false), cfg.variant, None, None, None),
            };
            let (account, account_error) = if local_model_port.is_some() {
                (None, None)
            } else {
                match manager.client().account_summary(variant).await {
                    Ok(account) => (Some(account), None),
                    Err(_) => (None, Some("本机账号不可用，请确认对应版本已登录")),
                }
            };
            let base_url = format!("http://127.0.0.1:{port}/v1");
            let redacted_key = redact_secret(&cfg.api_key);
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "running":running,"server_state":state,"version":version,
                        "variant":variant,"port":port,"base_url":base_url,"metrics":metrics,
                        "local_model_port":local_model_port,
                        "configured_port":cfg.port,"configured_variant":cfg.variant,
                        "config_path":file,"auto_start":cfg.auto_start,"api_key_preview":redacted_key,
                        "account":account,"account_error":account_error,"usage":manager.store().usage().ok(),
                    }))?
                );
            } else {
                println!(
                    "LoopBuddy · {state} · {}",
                    version.as_deref().unwrap_or("-")
                );
                if let Some(model_port) = local_model_port {
                    println!("  Local model : 127.0.0.1:{model_port}");
                } else {
                    println!("  Edition     : {variant}");
                }
                println!("  Base URL    : {base_url}");
                println!(
                    "  API Key     : {redacted_key} (stored in {})",
                    file.display()
                );
                if let Some(m) = metrics {
                    println!(
                        "  Requests    : {} (errors {})",
                        m.requests_total, m.errors_total
                    );
                }
                if let Some(acc) = account {
                    println!(
                        "  Account     : {} (region={}, expired={})",
                        acc.nickname.as_deref().unwrap_or("-"),
                        acc.region,
                        acc.is_expired
                    );
                } else if account_error.is_some() {
                    println!("  Account     : unavailable");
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
                        (Some(eff), Some(base))
                            if m.discount_active && (eff - base).abs() > 1e-9 =>
                        {
                            format!("{} (原价 {})", format_rate(eff), format_rate(base))
                        }
                        (Some(eff), _) => format_rate(eff),
                        _ => "-".to_string(),
                    };
                    let badges = if m.badges.is_empty() {
                        String::new()
                    } else {
                        let labels: Vec<_> = m
                            .badges
                            .iter()
                            .map(|b| {
                                if b.active {
                                    b.label.clone()
                                } else {
                                    format!("{} · 未生效", b.label)
                                }
                            })
                            .collect();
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
                if let (Some(amount), Some(end)) =
                    (credits.expiring_amount, &credits.next_expiry_at)
                {
                    println!("  Expiring    : {amount:.2} credits · {end}");
                }
                if let Some(v) = credits.reserved {
                    println!("  Reserved    : {v:.2} (breakdown)");
                }
                if let Some(v) = credits.bonus {
                    println!("  Bonus       : {v:.2} (included)");
                }
                for pkg in &credits.packages {
                    let exp = pkg.expires_at.as_deref().unwrap_or("-");
                    let number = |v: Option<f64>| {
                        v.map(|n| format!("{n:.2}"))
                            .unwrap_or_else(|| "-".to_string())
                    };
                    println!(
                        "  Package     : {} — {} / {} {} (expires: {})",
                        pkg.name,
                        number(pkg.remaining),
                        number(pkg.total),
                        pkg.unit,
                        exp
                    );
                }
            }
        }
        Commands::Serve {
            local_model_port, ..
        } => {
            let bound_port = manager.start_server().await?;
            let cfg = manager.config().await;
            println!("LoopBuddy listening on http://127.0.0.1:{bound_port}/v1");
            if let Some(model_port) = local_model_port {
                println!("  Local model : 127.0.0.1:{model_port}");
            } else {
                println!("  Edition     : {}", cfg.variant);
            }
            println!(
                "  Bearer Key  : {} (read full key from {})",
                redact_secret(&cfg.api_key),
                file.display()
            );
            println!("Press Ctrl+C to stop.");

            tokio::signal::ctrl_c().await?;
            println!("\nShutting down...");
            manager.stop_server().await?;
        }
        Commands::RotateKey => {
            let cfg = manager.rotate_api_key().await?;
            println!(
                "Rotated local API key -> {} (saved to {}, restart running listeners to apply)",
                redact_secret(&cfg.api_key),
                file.display()
            );
        }
    }

    Ok(0)
}

fn format_rate(rate: f64) -> String {
    if rate > 0.0 && rate < 0.005 {
        "<0.005x".into()
    } else {
        format!("{rate:.2}x")
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn tiny_positive_multiplier_is_distinct_from_free() {
        assert_eq!(super::format_rate(0.001), "<0.005x");
        assert_eq!(super::format_rate(0.0), "0.00x");
        assert_eq!(super::format_rate(0.29), "0.29x");
    }
}
