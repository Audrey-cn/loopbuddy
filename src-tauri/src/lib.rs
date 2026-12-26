use loopbuddy_core::{
    BridgeManager, BridgeSnapshot,
    config::Variant,
    upstream::{CreditsInfo, ModelInfo},
};
use serde::Serialize;
use std::str::FromStr;
use tauri::{
    AppHandle, Emitter, Manager, PhysicalPosition, State, WindowEvent,
    image::Image,
    menu::{Menu, MenuItem, PredefinedMenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
};
use tauri_plugin_updater::UpdaterExt;
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

use loopbuddy_core::{config::Preferences, diagnostics::Report};
use std::time::{Duration, Instant};
use tauri::utils::{config::BundleType, platform::bundle_type};
use tokio::sync::Mutex;

struct AppBridgeState {
    manager: BridgeManager,
    status: Mutex<PanelStatus>,
    installing: Mutex<()>,
}

#[derive(Default)]
struct PanelStatus {
    startup_error: Option<String>,
    generation: u64,
    quota: Option<(AccountKey, Instant, String)>,
}

// Only used in memory to disallow a late result belonging to another account or edition.
#[derive(PartialEq, Eq, Clone)]
struct AccountKey(
    Variant,
    bool,
    Option<String>,
    Option<String>,
    Option<String>,
);

fn account_key(snap: &BridgeSnapshot) -> AccountKey {
    let account = snap.account.as_ref();
    AccountKey(
        snap.variant,
        account.is_some(),
        account.and_then(|a| a.uid.clone()),
        account.and_then(|a| a.enterprise_id.clone()),
        account.and_then(|a| a.nickname.clone()),
    )
}

#[derive(Serialize)]
struct PanelSnapshot {
    #[serde(flatten)]
    state: BridgeSnapshot,
    startup_error: Option<String>,
    update_mode: &'static str,
    visible: bool,
}

fn visible(app: &AppHandle) -> bool {
    app.get_webview_window("main")
        .is_some_and(|w| w.is_visible().unwrap_or(false))
}

fn quota_label(remaining: Option<f64>, unlimited: bool) -> String {
    if unlimited {
        return "∞".into();
    }
    match remaining {
        Some(n) if n > 0.0 && n < 0.01 => "<0.01".into(),
        Some(n) if n >= 100.0 || n.fract() == 0.0 => format!("{n:.0}"),
        Some(n) => format!("{n:.2}"),
        None => "—".into(),
    }
}

fn render_tray(app: &AppHandle, snap: &BridgeSnapshot, status: &mut PanelStatus) {
    let enabled = snap.preferences.tray_quota;
    if status.quota.as_ref().is_some_and(|(owner, time, _)| {
        !enabled || *owner != account_key(snap) || time.elapsed() >= Duration::from_secs(360)
    }) {
        status.quota = None;
    }
    let amount = status
        .quota
        .as_ref()
        .map(|(_, _, v)| v.as_str())
        .unwrap_or("—");
    let quota = if enabled {
        format!("剩余积分  {amount}")
    } else {
        "菜单栏额度已关闭".into()
    };
    let service = if snap.running {
        format!("运行中 · {}", snap.port)
    } else {
        "服务已停止".into()
    };
    if let Some(tray) = app.tray_by_id("main-tray") {
        let _ = tray.set_title(if enabled { Some(amount) } else { None });
        let _ = tray.set_tooltip(Some(format!("LoopBuddy · {service}\n{quota}")));
    }
    if let Some(item) = app.try_state::<MenuItem<tauri::Wry>>() {
        let _ = item.set_text(quota);
    }
}

async fn panel(
    app: &AppHandle,
    state: &AppBridgeState,
    refresh_tray: bool,
) -> Result<PanelSnapshot, String> {
    let snap = state.manager.snapshot().await;
    let mut status = state.status.lock().await;
    if refresh_tray
        || status.quota.as_ref().is_some_and(|(owner, time, _)| {
            *owner != account_key(&snap) || time.elapsed() >= Duration::from_secs(360)
        })
    {
        render_tray(app, &snap, &mut status);
    }
    Ok(PanelSnapshot {
        state: snap,
        startup_error: status.startup_error.clone(),
        visible: visible(app),
        update_mode: if installer_suffix(bundle_type()).is_some() {
            "automatic"
        } else {
            "manual"
        },
    })
}

#[tauri::command]
async fn get_state(
    state: State<'_, AppBridgeState>,
    app: AppHandle,
) -> Result<PanelSnapshot, String> {
    panel(&app, &state, false).await
}

#[tauri::command]
async fn doctor(app: AppHandle) -> Result<Report, String> {
    match app.try_state::<AppBridgeState>() {
        Some(state) => Ok(state.manager.doctor(None).await),
        None => Ok(Report::initialization_failed()),
    }
}

#[tauri::command]
async fn set_preferences(
    preferences: Preferences,
    auto_start: bool,
    state: State<'_, AppBridgeState>,
    app: AppHandle,
) -> Result<PanelSnapshot, String> {
    let enable = preferences.tray_quota && !state.manager.config().await.preferences.tray_quota;
    state
        .manager
        .set_preferences(preferences, auto_start)
        .await
        .map_err(|e| e.to_string())?;
    if enable {
        let handle = app.clone();
        tauri::async_runtime::spawn(async move {
            let _ = load_quota(&handle).await;
        });
    }
    panel(&app, &state, true).await
}

async fn change_running(
    app: &AppHandle,
    state: &AppBridgeState,
    enabled: bool,
) -> Result<PanelSnapshot, String> {
    let _guard = state.installing.try_lock().map_err(|_| "UPDATE_BUSY")?;
    let result = state
        .manager
        .set_running(enabled)
        .await
        .map_err(|e| e.to_string());
    state.status.lock().await.startup_error = result.as_ref().err().cloned();
    let snap = panel(app, state, true).await?;
    result.map(|_| snap)
}

#[tauri::command]
async fn toggle_server(
    enabled: bool,
    state: State<'_, AppBridgeState>,
    app: AppHandle,
) -> Result<PanelSnapshot, String> {
    change_running(&app, &state, enabled).await
}

#[tauri::command]
async fn set_variant(
    variant: String,
    state: State<'_, AppBridgeState>,
    app: AppHandle,
) -> Result<PanelSnapshot, String> {
    let parsed = Variant::from_str(&variant).map_err(|e| e.to_string())?;
    state
        .manager
        .set_variant(parsed)
        .await
        .map_err(|e| e.to_string())?;
    clear_quota(&app, &state).await;
    panel(&app, &state, true).await
}

#[tauri::command]
async fn set_port(
    port: u16,
    state: State<'_, AppBridgeState>,
    app: AppHandle,
) -> Result<PanelSnapshot, String> {
    state
        .manager
        .set_port(port)
        .await
        .map_err(|e| e.to_string())?;
    state.status.lock().await.startup_error = None;
    panel(&app, &state, true).await
}

#[tauri::command]
async fn rotate_api_key(
    state: State<'_, AppBridgeState>,
    app: AppHandle,
) -> Result<PanelSnapshot, String> {
    state
        .manager
        .rotate_api_key()
        .await
        .map_err(|e| e.to_string())?;
    panel(&app, &state, false).await
}

const REFRESH_LIMIT: Duration = Duration::from_secs(40);

#[tauri::command]
async fn refresh_models(state: State<'_, AppBridgeState>) -> Result<Vec<ModelInfo>, String> {
    let snap = state.manager.snapshot().await;
    let models = tokio::time::timeout(
        REFRESH_LIMIT,
        state.manager.client().fetch_models(snap.variant),
    )
    .await
    .map_err(|_| "目录请求超时")?
    .map_err(|_| "无法获取模型目录，请检查登录和网络")?;
    if account_key(&snap) != account_key(&state.manager.snapshot().await) {
        return Err("账号已变化，请刷新".into());
    }
    Ok(models)
}

async fn clear_quota(app: &AppHandle, state: &AppBridgeState) {
    let snap = state.manager.snapshot().await;
    let mut status = state.status.lock().await;
    status.generation += 1;
    status.quota = None;
    render_tray(app, &snap, &mut status);
}

async fn load_quota(app: &AppHandle) -> Result<CreditsInfo, String> {
    let state = app
        .try_state::<AppBridgeState>()
        .ok_or("本机服务未初始化")?;
    let ticket = {
        let mut status = state.status.lock().await;
        status.generation += 1;
        status.generation
    };
    let snap = state.manager.snapshot().await;
    let credits = tokio::time::timeout(
        REFRESH_LIMIT,
        state.manager.client().fetch_credits(snap.variant),
    )
    .await
    .map_err(|_| "额度请求超时".to_owned())
    .and_then(|r| r.map_err(|_| "无法获取额度，请检查登录和网络".to_owned()));
    let current = state.manager.snapshot().await;
    let mut status = state.status.lock().await;
    if account_key(&snap) != account_key(&current) {
        render_tray(app, &current, &mut status);
        return Err("账号已变化，请刷新".into());
    }
    if status.generation == ticket && current.preferences.tray_quota {
        status.quota = credits.as_ref().ok().map(|q| {
            (
                account_key(&current),
                Instant::now(),
                quota_label(q.remaining, q.unlimited),
            )
        });
        render_tray(app, &current, &mut status);
    }
    credits
}

#[tauri::command]
async fn refresh_quota(app: AppHandle) -> Result<CreditsInfo, String> {
    load_quota(&app).await
}

#[tauri::command]
async fn open_releases() -> Result<(), String> {
    let url = "https://github.com/Audrey-cn/loopbuddy/releases/latest";
    #[cfg(target_os = "windows")]
    let (cmd, args) = ("rundll32", vec!["url.dll,FileProtocolHandler", url]);
    #[cfg(target_os = "linux")]
    let (cmd, args) = ("xdg-open", vec![url]);
    #[cfg(target_os = "macos")]
    let (cmd, args) = ("/usr/bin/open", vec![url]);
    let status = tokio::process::Command::new(cmd)
        .args(args)
        .status()
        .await
        .map_err(|e| e.to_string())?;
    if status.success() {
        Ok(())
    } else {
        Err("无法打开发布页".into())
    }
}

fn installer_suffix(bundle: Option<BundleType>) -> Option<&'static str> {
    match bundle? {
        BundleType::App | BundleType::Dmg => Some(".app.tar.gz"),
        BundleType::AppImage => Some(".AppImage"),
        BundleType::Deb => Some(".deb"),
        BundleType::Msi => Some(".msi"),
        BundleType::Nsis => Some(".exe"),
        _ => None,
    }
}

fn check_install(
    expected: &str,
    latest: &str,
    bundle: Option<BundleType>,
    path: &str,
) -> Result<(), String> {
    if expected != latest {
        return Err("UPDATE_CHANGED".into());
    }
    if !installer_suffix(bundle).is_some_and(|suffix| path.ends_with(suffix)) {
        return Err("UPDATE_MANUAL".into());
    }
    Ok(())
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

async fn latest_update(app: &AppHandle) -> Result<Option<tauri_plugin_updater::Update>, String> {
    let updater = app.updater().map_err(|e| e.to_string())?;
    tokio::time::timeout(Duration::from_secs(22), updater.check())
        .await
        .map_err(|_| "检查更新超时")?
        .map_err(|e| e.to_string())
}

async fn check_update_inner(app: &AppHandle) -> Result<UpdateCheckResult, String> {
    let current_version = app.package_info().version.to_string();
    match latest_update(app).await? {
        Some(update) => Ok(UpdateCheckResult {
            current_version,
            available: true,
            version: Some(update.version.clone()),
            date: update.date.map(|d| d.to_string()),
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

// Windows exits from within install(). Drain only after successful download and verification.
async fn install_after_drain(
    manager: &BridgeManager,
    install: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    let was_running = manager.server().is_running().await;
    manager.stop_server().await.map_err(|e| e.to_string())?;
    if let Err(err) = install() {
        if was_running {
            manager
                .start_server()
                .await
                .map_err(|e| format!("UPDATE_RESTORE_FAILED · {e}"))?;
        }
        return Err(err);
    }
    Ok(())
}

#[tauri::command]
async fn install_update_and_restart(
    expected_version: String,
    app: AppHandle,
    state: State<'_, AppBridgeState>,
) -> Result<(), String> {
    let _busy = state.installing.try_lock().map_err(|_| "正在更新")?;
    let update = latest_update(&app)
        .await?
        .ok_or_else(|| "UPDATE_CHANGED".to_string())?;
    check_install(
        &expected_version,
        &update.version,
        bundle_type(),
        update.download_url.path(),
    )?;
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
    let package = tokio::time::timeout(
        Duration::from_secs(300),
        update.download(
            |chunk_len, total_len| {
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
        ),
    )
    .await
    .map_err(|_| "下载更新超时")?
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
    install_after_drain(&state.manager, || {
        update.install(package).map_err(|e| e.to_string())
    })
    .await?;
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
async fn hide_popover(app: AppHandle) -> Result<(), String> {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.emit("panel-hidden", ());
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

fn toggle_popover_window(app: &AppHandle, anchor: Option<PhysicalPosition<f64>>) {
    let Some(window) = app.get_webview_window("main") else {
        return;
    };

    if window.is_visible().unwrap_or(false) {
        let _ = window.emit("panel-hidden", ());
        let _ = window.hide();
        return;
    }

    let monitor = anchor
        .and_then(|p| window.monitor_from_point(p.x, p.y).ok().flatten())
        .or_else(|| window.current_monitor().ok().flatten());
    if let Some(monitor) = monitor {
        let work = monitor.work_area();
        let scale = monitor.scale_factor();
        let (w, h) = (work.size.width as f64, work.size.height as f64);
        let width = (400.0 * scale).min((w - 16.0).max(1.0)).round();
        let height = (760.0 * scale).min((h - 16.0).max(1.0)).round();
        let _ = window.set_size(tauri::PhysicalSize::new(width as u32, height as u32));
        let (x, y) = (work.position.x as f64, work.position.y as f64);
        let pos = anchor.unwrap_or(PhysicalPosition::new(x + w / 2.0, y + (h - height) / 2.0));
        let left = (pos.x - width / 2.0).clamp(x + 8.0, (x + w - width - 8.0).max(x + 8.0));
        let top = (pos.y + 8.0).clamp(y + 8.0, (y + h - height - 8.0).max(y + 8.0));
        let _ = window.set_position(PhysicalPosition::new(left as i32, top as i32));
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

    tauri::Builder::default()
        .plugin(tauri_plugin_updater::Builder::new().build())
        .invoke_handler(tauri::generate_handler![
            get_state,
            doctor,
            set_preferences,
            open_releases,
            toggle_server,
            set_variant,
            set_port,
            rotate_api_key,
            refresh_models,
            refresh_quota,
            get_app_version,
            check_update,
            install_update_and_restart,
            hide_popover,
            copy_to_clipboard,
        ])
        .setup(move |app| {
            let manager = BridgeManager::init_default().ok();
            if let Some(manager) = manager.clone() {
                app.manage(AppBridgeState {
                    manager,
                    status: Mutex::new(PanelStatus::default()),
                    installing: Mutex::new(()),
                });
            } else {
                error!("无法加载本机配置，服务保持关闭。请在面板运行自检。");
            }
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);

            let open_item = MenuItem::with_id(app, "open", "显示/隐藏面板", true, None::<&str>)?;
            let toggle_item =
                MenuItem::with_id(app, "toggle", "启动 / 停止服务", true, None::<&str>)?;
            let check_update_item =
                MenuItem::with_id(app, "check-update", "检查更新", true, None::<&str>)?;
            let sep = PredefinedMenuItem::separator(app)?;
            let quit_item = MenuItem::with_id(app, "quit", "退出 LoopBuddy", true, None::<&str>)?;
            let quota_item =
                MenuItem::with_id(app, "quota", "菜单栏额度已关闭", false, None::<&str>)?;
            app.manage(quota_item.clone());
            let menu = Menu::with_items(
                app,
                &[
                    &open_item,
                    &quota_item,
                    &toggle_item,
                    &check_update_item,
                    &sep,
                    &quit_item,
                ],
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
                            let Some(state) = handle.try_state::<AppBridgeState>() else {
                                if !visible(&handle) {
                                    toggle_popover_window(&handle, None);
                                }
                                return;
                            };
                            let running = state.manager.server().is_running().await;
                            if let Err(err) = change_running(&handle, &state, !running).await {
                                error!("tray toggle failed: {err}");
                            }
                        });
                    }
                    "check-update" => {
                        if !visible(app) {
                            toggle_popover_window(app, None);
                        } else if let Some(window) = app.get_webview_window("main") {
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
                            let Some(state) = handle.try_state::<AppBridgeState>() else {
                                handle.exit(0);
                                return;
                            };
                            // Do not interrupt the installer's platform-specific file replacement.
                            let Ok(_guard) = state.installing.try_lock() else {
                                if !visible(&handle) {
                                    toggle_popover_window(&handle, None);
                                }
                                let _ = handle.emit("update-busy", ());
                                return;
                            };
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
                    if let WindowEvent::Focused(focused) = event {
                        if *focused {
                            let _ = win.emit("panel-opened", ());
                        } else {
                            let _ = win.emit("panel-hidden", ());
                            let _ = win.hide();
                        }
                    }
                });
            }

            let Some(startup_manager) = manager else {
                return Ok(());
            };
            let handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                let cfg = startup_manager.config().await;
                if cfg.auto_start {
                    match startup_manager.start_server().await {
                        Ok(port) => info!("auto-started LoopBuddy on 127.0.0.1:{port}"),
                        Err(err) => {
                            warn!("auto-start failed: {err}");
                            handle
                                .state::<AppBridgeState>()
                                .status
                                .lock()
                                .await
                                .startup_error = Some(err.to_string());
                        }
                    }
                }
                let state = handle.state::<AppBridgeState>();
                let _ = panel(&handle, &state, true).await;
                loop {
                    if startup_manager.config().await.preferences.tray_quota && !visible(&handle) {
                        let _ = load_quota(&handle).await;
                    }
                    tokio::time::sleep(Duration::from_secs(300)).await;
                }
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

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn update_must_match_user_selection_and_installer() {
        use BundleType::*;
        assert_eq!(
            check_install("1", "2", Some(Deb), "x.deb").unwrap_err(),
            "UPDATE_CHANGED"
        );
        for (kind, file) in [
            (App, "x.app.tar.gz"),
            (Dmg, "x.app.tar.gz"),
            (AppImage, "x.AppImage"),
            (Deb, "x.deb"),
            (Msi, "x.msi"),
            (Nsis, "x.exe"),
        ] {
            assert!(check_install("1", "1", Some(kind), file).is_ok());
        }
        assert!(check_install("1", "1", Some(Deb), "x.AppImage").is_err());
        assert!(check_install("1", "1", Some(Msi), "x.exe").is_err());
        assert!(check_install("1", "1", None, "x.exe").is_err());
    }

    #[tokio::test]
    async fn failed_install_restores_only_a_previously_running_listener() {
        use std::net::TcpListener;
        let reserve = || TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = reserve().local_addr().unwrap().port();
        let dir =
            std::env::temp_dir().join(format!("loopbuddy-install-{}-{port}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let store = loopbuddy_core::config::ConfigStore::with_dir(&dir);
        let manager = BridgeManager::init_with_store(store).unwrap();
        manager.set_port(port).await.unwrap();
        for live in [false, true] {
            manager.set_running(live).await.unwrap();
            let error = install_after_drain(&manager, || {
                let _exclusive = TcpListener::bind(("127.0.0.1", port)).unwrap();
                Err("fixture failed".into())
            })
            .await
            .unwrap_err();
            assert_eq!(error, "fixture failed");
            assert_eq!(manager.server().is_running().await, live);
        }
        manager.stop_server().await.unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn tray_does_not_report_unknown_or_positive_remainder_as_zero() {
        assert_eq!(quota_label(None, false), "—");
        assert_eq!(quota_label(Some(0.0), false), "0");
        assert_eq!(quota_label(Some(0.004), false), "<0.01");
        assert_eq!(quota_label(None, true), "∞");
    }
}
