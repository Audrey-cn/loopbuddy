use std::str::FromStr;
use tauri::{
    AppHandle, Manager, PhysicalPosition, State, WindowEvent,
    image::Image,
    menu::{Menu, MenuItem, PredefinedMenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
};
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
        .manage(AppBridgeState { manager })
        .invoke_handler(tauri::generate_handler![
            get_state,
            toggle_server,
            set_variant,
            set_port,
            rotate_api_key,
            refresh_models,
            refresh_quota,
            hide_popover,
            copy_to_clipboard,
        ])
        .setup(move |app| {
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);

            let open_item = MenuItem::with_id(app, "open", "显示/隐藏面板", true, None::<&str>)?;
            let toggle_item =
                MenuItem::with_id(app, "toggle", "启动 / 停止服务", true, None::<&str>)?;
            let sep = PredefinedMenuItem::separator(app)?;
            let quit_item = MenuItem::with_id(app, "quit", "退出 LoopBuddy", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&open_item, &toggle_item, &sep, &quit_item])?;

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
