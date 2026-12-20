use std::str::FromStr;
use serde::Serialize;
use tauri::{
    AppHandle, Emitter, Manager, PhysicalPosition, State, WindowEvent,
    image::Image,
    menu::{Menu, MenuItem, PredefinedMenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
};
use tauri_plugin_updater::UpdaterExt;
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;
use loopbuddy_core::{
    BridgeManager, BridgeSnapshot,
    config::Variant,
    upstream::{CreditsInfo, ModelInfo},
};

struct AppBridgeState {
    manager: BridgeManager,
}

#[tauri::command]
async fn get_state(state: State<'_, AppBridgeState>) -> Result<BridgeSnapshot, String> {
    Ok(state.manager.snapshot().await)
}

#[tauri::command]
async fn toggle_server(
    enabled: bool,
    state: State<'_, AppBridgeState>,
    app: AppHandle,
) -> Result<BridgeSnapshot, String> {
    state
        .manager
        .set_running(enabled)
        .await
        .map_err(|e| e.to_string())?;
    let snap = state.manager.snapshot().await;
    update_tray_tooltip(&app, &snap);
    Ok(snap)
}

#[tauri::command]
async fn set_variant(
    variant: String,
    state: State<'_, AppBridgeState>,
    app: AppHandle,
) -> Result<BridgeSnapshot, String> {
    let parsed = Variant::from_str(&variant).map_err(|e| e.to_string())?;
    state
        .manager
        .set_variant(parsed)
        .await
        .map_err(|e| e.to_string())?;
    let snap = state.manager.snapshot().await;
    update_tray_tooltip(&app, &snap);
    Ok(snap)
}

#[tauri::command]
async fn set_port(
    port: u16,
    state: State<'_, AppBridgeState>,
    app: AppHandle,
) -> Result<BridgeSnapshot, String> {
    state
        .manager
        .set_port(port)
        .await
        .map_err(|e| e.to_string())?;
    let snap = state.manager.snapshot().await;
    update_tray_tooltip(&app, &snap);
    Ok(snap)
}

#[tauri::command]
async fn rotate_api_key(state: State<'_, AppBridgeState>) -> Result<BridgeSnapshot, String> {
    state
        .manager
        .rotate_api_key()
        .await
        .map_err(|e| e.to_string())?;
    Ok(state.manager.snapshot().await)
}

#[tauri::command]
async fn refresh_models(state: State<'_, AppBridgeState>) -> Result<Vec<ModelInfo>, String> {
    state
        .manager
        .fetch_models()
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn refresh_quota(state: State<'_, AppBridgeState>) -> Result<CreditsInfo, String> {
    state
        .manager
        .fetch_credits()
        .await
        .map_err(|e| e.to_string())
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct UpdateCheckResult {
    current_version: String,
    available: bool,
    version: Option<String>,
    date: Option<String>,
    notes: Option<String>,
}

async fn check_update_inner(app: &AppHandle) -> Result<UpdateCheckResult, String> {
    let current_version = app.package_info().version.to_string();
    let updater = app.updater().map_err(|e| e.to_string())?;
    match updater.check().await.map_err(|e| e.to_string())? {
        Some(update) => Ok(UpdateCheckResult {
            current_version,
            available: true,
            version: Some(update.version.clone()),
            date: update
                .date
                .map(|d| d.to_string()),
            notes: update.body.clone(),
        }),
        None => Ok(UpdateCheckResult {
            current_version,
            available: false,
            version: None,
            date: None,
            notes: None,
        }),
    }
}

#[tauri::command]
fn get_app_version(app: AppHandle) -> String {
    app.package_info().version.to_string()
}

#[tauri::command]
async fn check_update(app: AppHandle) -> Result<UpdateCheckResult, String> {
    check_update_inner(&app).await
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct UpdateProgress {
    phase: String,
    downloaded: u64,
    content_length: Option<u64>,
    version: Option<String>,
    message: Option<String>,
}

#[tauri::command]
async fn install_update_and_restart(
    app: AppHandle,
    state: State<'_, AppBridgeState>,
) -> Result<(), String> {
    let updater = app.updater().map_err(|e| e.to_string())?;
    let update = updater
        .check()
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "没有可用更新".to_string())?;
    let version = update.version.clone();
    let _ = app.emit(
        "update-progress",
        UpdateProgress {
            phase: "started".into(),
            downloaded: 0,
            content_length: None,
            version: Some(version.clone()),
            message: Some(format!("正在准备下载 v{version}…")),
        },
    );
    let mut downloaded: u64 = 0;
    let mut last_emit: u64 = 0;
    let mut content_length: Option<u64> = None;
    let emit_handle = app.clone();
    let emit_version = version.clone();
    update
        .download_and_install(
            move |chunk_len, total_len| {
                downloaded += chunk_len as u64;
                if total_len.is_some() {
                    content_length = total_len;
                }
                if downloaded.saturating_sub(last_emit) >= 64 * 1024 || downloaded == last_emit {
                    last_emit = downloaded;
                    let _ = emit_handle.emit(
                        "update-progress",
                        UpdateProgress {
                            phase: "downloading".into(),
                            downloaded,
                            content_length,
                            version: Some(emit_version.clone()),
                            message: None,
                        },
                    );
                }
            },
            || {},
        )
        .await
        .map_err(|e| e.to_string())?;

    let _ = app.emit(
        "update-progress",
        UpdateProgress {
            phase: "installing".into(),
            downloaded,
            content_length,
            version: Some(version.clone()),
            message: Some(format!("已下载 v{version}，正在安装并重启…")),
        },
    );
    let _ = state.manager.stop_server().await;
    let _ = app.emit(
        "update-progress",
        UpdateProgress {
            phase: "restarting".into(),
            downloaded,
            content_length,
            version: Some(version),
            message: Some("安装完成，正在重启 LoopBuddy…".into()),
        },
    );
    app.restart();
}

#[tauri::command]
async fn restart_app(app: AppHandle, state: State<'_, AppBridgeState>) -> Result<(), String> {
    let _ = state.manager.stop_server().await;
    app.restart();
}

#[tauri::command]
async fn hide_popover(app: AppHandle) -> Result<(), String> {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.hide();
    }
    Ok(())
}

#[tauri::command]
async fn copy_to_clipboard(text: String) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        use std::process::Stdio;
        use tokio::io::AsyncWriteExt;
        let mut child = tokio::process::Command::new("pbcopy")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| e.to_string())?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(text.as_bytes())
                .await
                .map_err(|e| e.to_string())?;
        }
        let status = child.wait().await.map_err(|e| e.to_string())?;
        if !status.success() {
            return Err("pbcopy exited with non-zero status".into());
        }
        Ok(())
    }
    #[cfg(target_os = "windows")]
    {
        use std::process::Stdio;
        use tokio::io::AsyncWriteExt;
        let mut child = tokio::process::Command::new("cmd")
            .args(["/C", "clip"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| e.to_string())?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(text.as_bytes())
                .await
                .map_err(|e| e.to_string())?;
        }
        let status = child.wait().await.map_err(|e| e.to_string())?;
        if !status.success() {
            return Err("clip exited with non-zero status".into());
        }
        Ok(())
    }
    #[cfg(target_os = "linux")]
    {
        use std::process::Stdio;
        use tokio::io::AsyncWriteExt;
        let (bin, args): (&str, &[&str]) = if std::process::Command::new("wl-copy")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
        {
            ("wl-copy", &[])
        } else {
            ("xclip", &["-selection", "clipboard"])
        };
        let mut child = tokio::process::Command::new(bin)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| e.to_string())?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(text.as_bytes())
                .await
                .map_err(|e| e.to_string())?;
        }
        let status = child.wait().await.map_err(|e| e.to_string())?;
        if !status.success() {
            return Err(format!("{bin} exited with non-zero status"));
        }
        Ok(())
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        let _ = text;
        Err("native clipboard fallback unsupported on this OS".into())
    }
}

fn update_tray_tooltip(app: &AppHandle, snap: &BridgeSnapshot) {
    if let Some(tray) = app.tray_by_id("main-tray") {
        let status = if snap.running {
            format!("LoopBuddy — Running ({})", snap.base_url)
        } else {
            "LoopBuddy — Stopped".to_string()
        };
        let _ = tray.set_tooltip(Some(&status));
    }
}

fn toggle_popover_window(app: &AppHandle, anchor: Option<PhysicalPosition<f64>>) {
    let Some(window) = app.get_webview_window("main") else {
        return;
    };

    if window.is_visible().unwrap_or(false) {
        let _ = window.hide();
        return;
    }

    if let Some(pos) = anchor {
        let size = window.outer_size().ok();
        let win_width = size.map(|s| s.width as f64).unwrap_or(400.0);
        let win_height = size.map(|s| s.height as f64).unwrap_or(760.0);
        let target_x = (pos.x - win_width / 2.0).max(8.0) as i32;
        let mut target_y = (pos.y + 8.0).max(8.0);
        // Keep the popover fully on-screen when it is taller than the space below the tray icon.
        if let Ok(Some(monitor)) = window.current_monitor() {
            let work = monitor.work_area();
            let bottom = (work.position.y + work.size.height as i32) as f64;
            let top = work.position.y as f64;
            if target_y + win_height > bottom {
                target_y = (bottom - win_height).max(top);
            }
        }
        let _ = window.set_position(PhysicalPosition::new(target_x, target_y as i32));
    }

    let _ = window.show();
    let _ = window.set_focus();
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_target(false)
        .try_init();

    let manager = BridgeManager::init_default().expect("failed to initialize BridgeManager");
    let startup_manager = manager.clone();

    tauri::Builder::default()
        .plugin(tauri_plugin_updater::Builder::new().build())
        .manage(AppBridgeState { manager })
        .invoke_handler(tauri::generate_handler![
            get_state,
            toggle_server,
            set_variant,
            set_port,
            rotate_api_key,
            refresh_models,
            refresh_quota,
            get_app_version,
            check_update,
            install_update_and_restart,
            restart_app,
            hide_popover,
            copy_to_clipboard,
        ])
        .setup(move |app| {
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);

            let open_item = MenuItem::with_id(app, "open", "显示/隐藏面板", true, None::<&str>)?;
            let toggle_item =
                MenuItem::with_id(app, "toggle", "启动 / 停止服务", true, None::<&str>)?;
            let check_update_item =
                MenuItem::with_id(app, "check-update", "检查更新", true, None::<&str>)?;
            let sep = PredefinedMenuItem::separator(app)?;
            let quit_item = MenuItem::with_id(app, "quit", "退出 LoopBuddy", true, None::<&str>)?;
            let menu = Menu::with_items(
                app,
                &[&open_item, &toggle_item, &check_update_item, &sep, &quit_item],
            )?;

            let tray_icon = Image::from_bytes(include_bytes!("../icons/tray-template.png"))?;

            let _tray = TrayIconBuilder::with_id("main-tray")
                .icon_templated(tray_icon)
                .tooltip("LoopBuddy")
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "open" => toggle_popover_window(app, None),
                    "toggle" => {
                        let handle = app.clone();
                        tauri::async_runtime::spawn(async move {
                            let state = handle.state::<AppBridgeState>();
                            let running = state.manager.server().is_running().await;
                            if let Err(err) = state.manager.set_running(!running).await {
                                error!("tray toggle failed: {err}");
                                return;
                            }
                            let snap = state.manager.snapshot().await;
                            update_tray_tooltip(&handle, &snap);
                        });
                    }
                    "check-update" => {
                        if let Some(window) = app.get_webview_window("main") {
                            let _ = window.show();
                            let _ = window.set_focus();
                        }
                        let handle = app.clone();
                        tauri::async_runtime::spawn(async move {
                            match check_update_inner(&handle).await {
                                Ok(res) if res.available => {
                                    let _ = handle.emit("update-available", res);
                                }
                                Ok(_) => {
                                    let _ = handle.emit("update-none", ());
                                }
                                Err(err) => {
                                    warn!("update check failed: {err}");
                                    let _ = handle.emit("update-error", err);
                                }
                            }
                        });
                    }
                    "quit" => {
                        let handle = app.clone();
                        tauri::async_runtime::spawn(async move {
                            let state = handle.state::<AppBridgeState>();
                            let _ = state.manager.stop_server().await;
                            handle.exit(0);
                        });
                    }
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        rect,
                        ..
                    } = event
                    {
                        let anchor = match (rect.position, rect.size) {
                            (tauri::Position::Physical(p), tauri::Size::Physical(s)) => {
                                Some(PhysicalPosition::new(
                                    p.x as f64 + s.width as f64 / 2.0,
                                    p.y as f64 + s.height as f64,
                                ))
                            }
                            (tauri::Position::Logical(p), tauri::Size::Logical(s)) => {
                                Some(PhysicalPosition::new(p.x + s.width / 2.0, p.y + s.height))
                            }
                            _ => None,
                        };
                        toggle_popover_window(tray.app_handle(), anchor);
                    }
                })
                .build(app)?;

            if let Some(window) = app.get_webview_window("main") {
                #[cfg(target_os = "macos")]
                {
                    use tauri::window::{Effect, EffectState, EffectsBuilder};
                    let _ = window.set_effects(
                        EffectsBuilder::new()
                            .effect(Effect::Popover)
                            .state(EffectState::Active)
                            .radius(14.0)
                            .build(),
                    );
                }
                let win = window.clone();
                window.on_window_event(move |event| {
                    if let WindowEvent::Focused(false) = event {
                        let _ = win.hide();
                    }
                });
            }

            let handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                let cfg = startup_manager.config().await;
                if cfg.auto_start {
                    match startup_manager.start_server().await {
                        Ok(port) => info!("auto-started LoopBuddy on 127.0.0.1:{port}"),
                        Err(err) => warn!("auto-start failed: {err}"),
                    }
                }
                let snap = startup_manager.snapshot().await;
                update_tray_tooltip(&handle, &snap);
            });

            // Debug aid: `LOOPBUDDY_SHOW_WINDOW=1` opens the popover at launch.
            if std::env::var("LOOPBUDDY_SHOW_WINDOW").is_ok_and(|v| v != "0") {
                if let Some(window) = app.get_webview_window("main") {
                    let _ = window.center();
                    let _ = window.show();
                    let _ = window.set_focus();
                }
            }

            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running LoopBuddy");
}
