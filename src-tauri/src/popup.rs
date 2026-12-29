use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use tauri::{Emitter, PhysicalPosition, PhysicalSize, WebviewWindow};

static PINNED: AtomicBool = AtomicBool::new(false);
static HEIGHT: AtomicU32 = AtomicU32::new(760);

pub fn is_pinned() -> bool {
    PINNED.load(Ordering::SeqCst)
}

pub fn height() -> f64 {
    f64::from(HEIGHT.load(Ordering::Relaxed))
}

pub fn hide(window: &WebviewWindow) {
    PINNED.store(false, Ordering::SeqCst);
    let _ = window.emit("panel-hidden", ());
    let _ = window.hide();
}

#[tauri::command]
pub fn set_pinned(window: WebviewWindow, pinned: bool) -> Result<bool, String> {
    let pinned = pinned && window.is_visible().map_err(|err| err.to_string())?;
    PINNED.store(pinned, Ordering::SeqCst);
    Ok(pinned)
}

fn vertical_bounds(top: i32, available: u32, current: i32, logical: f64, scale: f64) -> (i32, u32) {
    let margin = 8.min(available.saturating_sub(1) / 2);
    let limit = available.saturating_sub(2 * margin).max(1);
    let size = (logical * scale).round().clamp(1.0, f64::from(limit)) as u32;
    let min = top + margin as i32;
    let max = min + (limit - size) as i32;
    (current.clamp(min, max), size)
}

#[tauri::command]
pub fn fit_panel(window: WebviewWindow, height: f64) -> Result<(), String> {
    if !height.is_finite() || height <= 0.0 {
        return Err("无效的面板高度".into());
    }
    let logical = height.ceil().min(760.0);
    HEIGHT.store(logical as u32, Ordering::Relaxed);
    if !window.is_visible().map_err(|err| err.to_string())? {
        return Ok(());
    }
    let Some(monitor) = window.current_monitor().map_err(|err| err.to_string())? else {
        return Ok(());
    };
    let work = monitor.work_area();
    let pos = window.outer_position().map_err(|err| err.to_string())?;
    let size = window.inner_size().map_err(|err| err.to_string())?;
    let (top, target) = vertical_bounds(
        work.position.y,
        work.size.height,
        pos.y,
        logical,
        monitor.scale_factor(),
    );
    if size.height != target {
        window
            .set_size(PhysicalSize::new(size.width, target))
            .map_err(|err| err.to_string())?;
    }
    if pos.y != top {
        window
            .set_position(PhysicalPosition::new(pos.x, top))
            .map_err(|err| err.to_string())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::vertical_bounds;

    #[test]
    fn fits_scaled_content_inside_offset_work_area() {
        assert_eq!(vertical_bounds(-900, 800, -200, 240.0, 2.0), (-588, 480));
        assert_eq!(vertical_bounds(40, 900, 60, 300.0, 1.25), (60, 375));
        assert_eq!(vertical_bounds(40, 900, 60, 1200.0, 2.0), (48, 884));
        assert_eq!(vertical_bounds(0, 1, 20, 20.0, 1.0), (0, 1));
    }
}
