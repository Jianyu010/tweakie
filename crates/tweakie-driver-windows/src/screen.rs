//! Cursor position and monitor geometry.
//!
//! Everything here reads physical pixels. The process switches to per-monitor DPI awareness v2 once
//! ([`init_dpi`]), so `GetCursorPos` and `GetMonitorInfoW` agree with the pixels Windows.Graphics.
//! Capture returns. Coordinates cross the driver boundary as fractions of the monitor's full rect,
//! origin top-left, as the `OsDriver` contract requires.

use std::mem::size_of;
use std::sync::Once;

use tweakie_driver::{CursorPosition, DisplayId, DriverError, Result};
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITOR_DEFAULTTONEAREST,
    MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromPoint, MonitorFromWindow,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;
use windows::core::BOOL;

/// Switch the process to per-monitor DPI awareness v2, once.
///
/// The Tauri app may already have set it through its manifest, and Windows rejects the call after a
/// window exists. Failure therefore means "already configured" and is ignored, not an error.
pub(crate) fn init_dpi() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        // SAFETY: a process-wide setting with no arguments that can outlive this call.
        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        }
    });
}

/// The cursor position on the monitor it is on.
pub(crate) fn cursor() -> Result<CursorPosition> {
    let mut point = POINT::default();
    // SAFETY: `point` is a valid out-pointer.
    unsafe { GetCursorPos(&mut point) }
        .map_err(|e| os("cursor", format!("GetCursorPos failed: {e}")))?;

    // SAFETY: a plain point-to-monitor lookup; no borrowed state.
    let mut monitor = unsafe { MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST) };
    if monitor.0.is_null() {
        // SAFETY: as above; the primary monitor always exists in an interactive session.
        monitor = unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) };
    }
    let info = monitor_info(monitor).ok_or_else(|| {
        os(
            "cursor",
            "could not read the monitor under the cursor".into(),
        )
    })?;
    let (x, y) = normalize(point, info.rcMonitor);

    Ok(CursorPosition {
        display: display_id(monitor),
        x,
        y,
    })
}

/// The driver-facing id of a monitor. `HMONITOR` is stable for as long as the monitor is attached.
pub(crate) fn display_id(monitor: HMONITOR) -> DisplayId {
    DisplayId(monitor.0 as usize as u64)
}

/// Every attached monitor, in the order Windows enumerates them. The Recorder captures the one
/// under the cursor at 2 fps and the others at one frame every 2 s (ADR-0003).
pub(crate) fn displays() -> Result<Vec<DisplayId>> {
    let mut list: Vec<DisplayId> = Vec::new();
    // SAFETY: `list` outlives the call; the callback only appends to it.
    let ok = unsafe {
        EnumDisplayMonitors(
            None,
            None,
            Some(collect_monitor),
            LPARAM(&mut list as *mut Vec<DisplayId> as isize),
        )
    };
    if ok.as_bool() && !list.is_empty() {
        Ok(list)
    } else {
        Err(os("displays", "no monitor could be enumerated".into()))
    }
}

unsafe extern "system" fn collect_monitor(
    monitor: HMONITOR,
    _: HDC,
    _: *mut RECT,
    data: LPARAM,
) -> BOOL {
    // SAFETY: `displays` passes a pointer to a live Vec that outlives the enumeration.
    let list = unsafe { &mut *(data.0 as *mut Vec<DisplayId>) };
    list.push(display_id(monitor));
    BOOL(1)
}

/// The monitor to capture: the requested one when it still exists, otherwise the one under the
/// cursor, otherwise the primary. Returns the monitor and its full rect in physical pixels.
pub(crate) fn monitor_rect(display: Option<DisplayId>) -> Option<(HMONITOR, RECT)> {
    if let Some(DisplayId(id)) = display {
        let monitor = HMONITOR(id as usize as *mut std::ffi::c_void);
        if let Some(info) = monitor_info(monitor) {
            return Some((monitor, info.rcMonitor));
        }
    }

    let mut point = POINT::default();
    // SAFETY: `point` is a valid out-pointer.
    if unsafe { GetCursorPos(&mut point) }.is_ok() {
        // SAFETY: a plain point-to-monitor lookup; no borrowed state.
        let monitor = unsafe { MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST) };
        if let Some(info) = monitor_info(monitor) {
            return Some((monitor, info.rcMonitor));
        }
    }

    // SAFETY: the primary monitor always exists in an interactive session.
    let monitor = unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) };
    monitor_info(monitor).map(|info| (monitor, info.rcMonitor))
}

/// The full rect of the monitor that contains `window` (the nearest one when it straddles two).
pub(crate) fn window_monitor_rect(window: HWND) -> Option<RECT> {
    // SAFETY: a plain window-to-monitor lookup; no borrowed state.
    let monitor = unsafe { MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST) };
    monitor_info(monitor).map(|info| info.rcMonitor)
}

/// The display the window is on. Unlike the cursor, this stays right when the user switches
/// windows from the keyboard.
pub(crate) fn window_display(window: HWND) -> Option<DisplayId> {
    // SAFETY: a plain window-to-monitor lookup; no borrowed state.
    let monitor = unsafe { MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST) };
    (!monitor.0.is_null()).then(|| display_id(monitor))
}

/// The monitor's full rect in physical pixels (`rcMonitor`, not the work area).
pub(crate) fn monitor_info(monitor: HMONITOR) -> Option<MONITORINFO> {
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: `info.cbSize` is set as the API requires and `info` is a valid out-pointer.
    unsafe { GetMonitorInfoW(monitor, &mut info) }
        .as_bool()
        .then_some(info)
}

/// The display under a screen point and the point as fractions of that display.
///
/// Used by the input watch: a click's `MSLLHOOKSTRUCT` point is in physical screen coordinates,
/// while the driver contract carries the display id and fractions.
pub(crate) fn point_fractions(point: POINT) -> Option<(DisplayId, f64, f64)> {
    // SAFETY: a plain point-to-monitor lookup; no borrowed state.
    let monitor = unsafe { MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST) };
    let info = monitor_info(monitor)?;
    let (x, y) = normalize(point, info.rcMonitor);
    Some((display_id(monitor), x, y))
}

/// Normalize `point` against `rect` to 0..=1 fractions, origin top-left, clamped to the monitor.
///
/// Split out so the arithmetic (including negative virtual coordinates on a left-hand monitor) is
/// testable without a desktop.
pub(crate) fn normalize(point: POINT, rect: RECT) -> (f64, f64) {
    let fraction = |value: i32, origin: i32, length: i32| {
        let length = f64::from(length);
        if length > 0.0 {
            ((f64::from(value) - f64::from(origin)) / length).clamp(0.0, 1.0)
        } else {
            0.0
        }
    };
    (
        fraction(point.x, rect.left, rect.right - rect.left),
        fraction(point.y, rect.top, rect.bottom - rect.top),
    )
}

fn os(operation: &'static str, message: String) -> DriverError {
    DriverError::Os { operation, message }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT {
            left,
            top,
            right,
            bottom,
        }
    }

    #[test]
    fn normalizes_against_the_monitor_rect() {
        let monitor = rect(0, 0, 1920, 1080);
        assert_eq!(normalize(POINT { x: 480, y: 540 }, monitor), (0.25, 0.5));
        assert_eq!(normalize(POINT { x: 0, y: 0 }, monitor), (0.0, 0.0));
        assert_eq!(normalize(POINT { x: 1920, y: 1080 }, monitor), (1.0, 1.0));
    }

    #[test]
    fn handles_a_monitor_left_of_the_primary() {
        let monitor = rect(-1920, 0, 0, 1080);
        assert_eq!(normalize(POINT { x: -960, y: 540 }, monitor), (0.5, 0.5));
    }

    #[test]
    fn clamps_points_outside_the_monitor() {
        let monitor = rect(0, 0, 1920, 1080);
        assert_eq!(normalize(POINT { x: -200, y: 2000 }, monitor), (0.0, 1.0));
    }

    #[test]
    fn a_zero_sized_monitor_yields_zeros() {
        assert_eq!(
            normalize(POINT { x: 10, y: 10 }, rect(0, 0, 0, 0)),
            (0.0, 0.0)
        );
    }

    #[test]
    #[ignore = "needs an interactive desktop and a monitor"]
    fn displays_live() {
        let monitors = displays().expect("monitors");
        println!("{monitors:?}");
        assert!(!monitors.is_empty());
        assert!(monitors.iter().all(|display| display.0 != 0));
    }

    #[test]
    #[ignore = "needs an interactive desktop and a monitor"]
    fn cursor_live() {
        let cursor = cursor().expect("cursor");
        println!("{cursor:?}");
        assert!((0.0..=1.0).contains(&cursor.x));
        assert!((0.0..=1.0).contains(&cursor.y));
        assert_ne!(cursor.display.0, 0);
    }
}
