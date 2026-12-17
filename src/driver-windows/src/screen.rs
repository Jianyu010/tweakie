//! Cursor position and monitor geometry.
//!
//! Everything here reads physical pixels. The process switches to per-monitor DPI awareness v2 once
//! ([`init_dpi`]), so `GetCursorPos` and `GetMonitorInfoW` agree with the pixels Windows.Graphics.
//! Capture returns. Coordinates cross the driver boundary as fractions of the monitor's full rect,
//! origin top-left, as the `OsDriver` contract requires.

use std::mem::size_of;
use std::sync::Once;

use driver::{CapturePolicy, CursorPosition, DisplayId, DriverError, Rect, Result, VisibleWindow};
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Dwm::{
    DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITOR_DEFAULTTONEAREST,
    MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromPoint, MonitorFromWindow,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForMonitor, MDT_EFFECTIVE_DPI,
    SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GW_OWNER, GWL_EXSTYLE, GetClassNameW, GetCursorPos, GetForegroundWindow,
    GetShellWindow, GetWindow, GetWindowLongW, GetWindowRect, IsIconic, IsWindowVisible,
    WS_EX_TOOLWINDOW,
};
use windows::core::BOOL;

use crate::process;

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

/// The logical size of one physical-pixel length on `monitor`. The process is per-monitor DPI
/// aware, so physical pixels divided by this scale give the global logical points Tauri's window
/// geometry (and `Monitor::scale_factor`) use. A failed query keeps the 96-DPI reading.
fn monitor_scale(monitor: HMONITOR) -> f64 {
    let (mut x, mut y) = (96u32, 96u32);
    // SAFETY: two valid out-pointers; no borrowed state.
    let ok = unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut x, &mut y) }.is_ok();
    if !ok || x == 0 {
        return 1.0;
    }
    f64::from(x) / 96.0
}

/// Full bounds of `display` in global logical points (origin at the primary display's top-left),
/// matching [`super::WindowsDriver::display_bounds`]'s contract and Tauri's monitor geometry.
pub(crate) fn display_bounds(display: DisplayId) -> Result<Rect> {
    let DisplayId(id) = display;
    let monitor = HMONITOR(id as usize as *mut std::ffi::c_void);
    let info =
        monitor_info(monitor).ok_or_else(|| os("display_bounds", "unknown display".into()))?;
    let scale = monitor_scale(monitor);
    let rect = info.rcMonitor;
    Ok(Rect {
        x: f64::from(rect.left) / scale,
        y: f64::from(rect.top) / scale,
        width: f64::from(rect.right - rect.left) / scale,
        height: f64::from(rect.bottom - rect.top) / scale,
    })
}

/// Normalizes a global rect in physical pixels against a display's bounds, clamped to `0..=1`.
///
/// Split out so the arithmetic (mixed-DPI monitors, negative virtual coordinates) is testable
/// without a desktop.
pub(crate) fn normalize_rect_against_bounds(
    window: (f64, f64, f64, f64),
    bounds: (f64, f64, f64, f64),
) -> Rect {
    let (wx, wy, ww, wh) = window;
    let (bx, by, bw, bh) = bounds;
    if bw <= 0.0 || bh <= 0.0 {
        return Rect {
            x: 0.0,
            y: 0.0,
            width: 0.0,
            height: 0.0,
        };
    }
    let left = ((wx - bx) / bw).clamp(0.0, 1.0);
    let top = ((wy - by) / bh).clamp(0.0, 1.0);
    let right = ((wx + ww - bx) / bw).clamp(left, 1.0);
    let bottom = ((wy + wh - by) / bh).clamp(top, 1.0);
    Rect {
        x: left,
        y: top,
        width: right - left,
        height: bottom - top,
    }
}

struct VisibleSearch {
    policy: *const CapturePolicy,
    own: u32,
    foreground_owner: u32,
    foreground_app: Option<u32>,
    frontmost_marked: bool,
    out: Vec<VisibleWindow>,
}

/// Visible top-level application windows in front-to-back Z-order, for the companion's model-free
/// geometry (`AttentionWorkingSet`). Reads `GetForegroundWindow` for the focused-window marker,
/// excludes Tweakie's windows, the desktop/shell and cloaked or minimized windows, and redacts
/// `app`/`title` to `None` for apps the [`CapturePolicy`] excludes while keeping geometry and a
/// stable `window_id` so an excluded window still occludes like any other.
pub(crate) fn visible_windows(policy: &CapturePolicy) -> Result<Vec<VisibleWindow>> {
    // SAFETY: no arguments; returns the current foreground window or null.
    let foreground = unsafe { GetForegroundWindow() };
    let foreground_owner = process::window_owner(foreground);
    let (foreground_pid, _) = process::window_app(foreground);
    let mut search = VisibleSearch {
        policy,
        own: std::process::id(),
        foreground_owner,
        foreground_app: (foreground_pid != 0).then_some(foreground_pid),
        frontmost_marked: false,
        out: Vec::new(),
    };
    // SAFETY: the callback only touches `search` during this synchronous enumeration, and `search`
    // (and the policy it points at) outlive the call.
    let ok = unsafe {
        EnumWindows(
            Some(collect_visible),
            LPARAM(&mut search as *mut VisibleSearch as isize),
        )
    };
    if ok.is_err() {
        return Err(os("visible_windows", "EnumWindows failed".into()));
    }
    Ok(search.out)
}

/// Visible modal dialogs: enabled windows whose owner is disabled, which is what Windows does
/// while a modal dialog is up. Read-only; it never activates, closes or inspects the dialog.
pub(crate) fn modal_dialogs(pid: Option<u32>) -> Result<usize> {
    let mut search = ModalSearch { pid, count: 0 };
    // SAFETY: the callback only touches `search` during this synchronous enumeration.
    let ok = unsafe {
        EnumWindows(
            Some(collect_modal),
            LPARAM(&mut search as *mut ModalSearch as isize),
        )
    };
    if ok.is_err() {
        return Err(os("modal_dialogs", "EnumWindows failed".into()));
    }
    Ok(search.count)
}

struct ModalSearch {
    pid: Option<u32>,
    count: usize,
}

unsafe extern "system" fn collect_modal(window: HWND, param: LPARAM) -> BOOL {
    // SAFETY: `modal_dialogs` passes a live `ModalSearch` that outlives the synchronous
    // enumeration.
    let search = unsafe { &mut *(param.0 as *mut ModalSearch) };
    // SAFETY: plain state queries on the enumerated window; no borrowed state.
    if !unsafe { IsWindowVisible(window) }.as_bool()
        || unsafe { IsIconic(window) }.as_bool()
        || !unsafe { IsWindowEnabled(window) }.as_bool()
        || process::window_owner(window) == std::process::id()
        || search
            .pid
            .is_some_and(|pid| process::window_owner(window) != pid)
    {
        return BOOL(1);
    }
    // Cloaked and tool windows are secondary surfaces, never modal. No size floor here: a
    // compact confirmation box is a real dialog, and the disabled owner below is what
    // distinguishes a dialog from a helper.
    let style = unsafe { GetWindowLongW(window, GWL_EXSTYLE) } as u32;
    if style & WS_EX_TOOLWINDOW.0 != 0 || is_system_window(window) || is_cloaked(window) {
        return BOOL(1);
    }
    if let Ok(owner) = (unsafe { GetWindow(window, GW_OWNER) })
        && !unsafe { IsWindowEnabled(owner) }.as_bool()
    {
        search.count += 1;
    }
    BOOL(1)
}

unsafe extern "system" fn collect_visible(window: HWND, param: LPARAM) -> BOOL {
    // SAFETY: `visible_windows` passes a pointer to a live `VisibleSearch` that outlives the
    // synchronous enumeration; the policy pointer stays valid for the same duration.
    let search = unsafe { &mut *(param.0 as *mut VisibleSearch) };
    // SAFETY: as above.
    let policy = unsafe { &*search.policy };

    // SAFETY: plain state queries on the enumerated window; no borrowed state.
    if !unsafe { IsWindowVisible(window) }.as_bool() || unsafe { IsIconic(window) }.as_bool() {
        return BOOL(1);
    }
    let owner = process::window_owner(window);
    if owner == 0 || owner == search.own {
        return BOOL(1);
    }
    let style = unsafe { GetWindowLongW(window, GWL_EXSTYLE) } as u32;
    if style & WS_EX_TOOLWINDOW.0 != 0 || is_system_window(window) || is_cloaked(window) {
        return BOOL(1);
    }
    let Some(frame) = window_frame(window) else {
        return BOOL(1);
    };
    // SAFETY: a plain window-to-monitor lookup; no borrowed state.
    let monitor = unsafe { MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST) };
    let Some(info) = monitor_info(monitor) else {
        return BOOL(1);
    };
    let scale = monitor_scale(monitor);
    let (width, height) = (
        f64::from(frame.right - frame.left),
        f64::from(frame.bottom - frame.top),
    );
    // Tiny utility popovers, tooltips and 1x1 helpers are not part of the working set; compare
    // logical sizes so the cut-off means the same thing at every DPI.
    if width / scale < 160.0 || height / scale < 120.0 {
        return BOOL(1);
    }

    // A UWP window is owned by ApplicationFrameHost.exe; `window_app` names the hosted app. Its
    // path is the stable id on Windows, never its display name.
    let (app_pid, path) = process::window_app(window);
    if app_pid == search.own {
        return BOOL(1);
    }
    let app_id = path
        .as_ref()
        .map(|path| path.to_string_lossy().into_owned())
        .filter(|id| !id.trim().is_empty());
    let allowed = !policy.is_excluded_parts(app_id.as_deref(), (app_pid != 0).then_some(app_pid));
    let rect = normalize_rect_against_bounds(
        (f64::from(frame.left), f64::from(frame.top), width, height),
        (
            f64::from(info.rcMonitor.left),
            f64::from(info.rcMonitor.top),
            f64::from(info.rcMonitor.right - info.rcMonitor.left),
            f64::from(info.rcMonitor.bottom - info.rcMonitor.top),
        ),
    );
    if rect.width <= 0.0 || rect.height <= 0.0 {
        return BOOL(1);
    }

    let focused = if search.frontmost_marked {
        false
    } else {
        let matches_app = search.foreground_app.is_some_and(|pid| app_pid == pid)
            || (search.foreground_app.is_none() && owner == search.foreground_owner);
        if matches_app {
            search.frontmost_marked = true;
        }
        matches_app
    };
    let title = allowed
        .then(|| process::window_title(window))
        .flatten()
        .filter(|title| !title.trim().is_empty());

    search.out.push(VisibleWindow {
        window_id: window.0 as usize as u64,
        app: allowed.then_some(app_id).flatten(),
        title,
        display: display_id(monitor),
        rect,
        focused,
    });
    BOOL(1)
}

/// The desktop and the shell's own windows are always-present full-screen or edge surfaces, not
/// application windows. They would otherwise dominate occlusion geometry without being "apps".
pub(crate) fn is_system_window(window: HWND) -> bool {
    // SAFETY: no arguments; returns the shell's desktop window or null.
    let shell = unsafe { GetShellWindow() };
    if !shell.0.is_null() && window == shell {
        return true;
    }
    matches!(
        window_class(window).as_deref(),
        Some(
            "Progman"
                | "WorkerW"
                | "Shell_TrayWnd"
                | "Shell_SecondaryTrayWnd"
                | "NotifyIconOverflowWindow"
        )
    )
}

fn window_class(window: HWND) -> Option<String> {
    let mut buffer = [0u16; 256];
    // SAFETY: `buffer` has room for 256 UTF-16 code units; the API writes at most that many.
    let length = unsafe { GetClassNameW(window, &mut buffer) };
    (length > 0).then(|| String::from_utf16_lossy(&buffer[..length as usize]))
}

pub(crate) fn is_cloaked(window: HWND) -> bool {
    let mut cloaked = 0u32;
    // SAFETY: `cloaked` is a valid out-pointer of the size the attribute expects.
    let ok = unsafe {
        DwmGetWindowAttribute(
            window,
            DWMWA_CLOAKED,
            (&mut cloaked as *mut u32).cast(),
            size_of::<u32>() as u32,
        )
    };
    ok.is_ok() && cloaked != 0
}

/// The window's visible frame in physical pixels. DWM's extended frame bounds exclude the
/// invisible resize border `GetWindowRect` includes, so docking geometry matches what the user
/// sees; the plain rect is the fallback when DWM has no answer.
fn window_frame(window: HWND) -> Option<RECT> {
    let mut rect = RECT::default();
    // SAFETY: `rect` is a valid out-pointer of the size the attribute expects.
    let dwm = unsafe {
        DwmGetWindowAttribute(
            window,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&mut rect as *mut RECT).cast(),
            size_of::<RECT>() as u32,
        )
    };
    if dwm.is_ok() && rect.right > rect.left && rect.bottom > rect.top {
        return Some(rect);
    }
    // SAFETY: `rect` is a valid out-pointer.
    unsafe { GetWindowRect(window, &mut rect) }
        .ok()
        .map(|()| rect)
}

/// Whether `window` reaches the smallest size counted as an app window (160x120 logical pixels),
/// the floor `visible_windows` and the macOS behind-own scan share (#605).
pub(crate) fn is_app_sized(window: HWND) -> bool {
    let Some(frame) = window_frame(window) else {
        return false;
    };
    // SAFETY: a plain window-to-monitor lookup; no borrowed state.
    let monitor = unsafe { MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST) };
    let scale = monitor_scale(monitor);
    f64::from(frame.right - frame.left) / scale >= 160.0
        && f64::from(frame.bottom - frame.top) / scale >= 120.0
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
    fn normalizes_a_window_against_its_display() {
        let display = (0.0, 0.0, 1920.0, 1080.0);
        assert_eq!(
            normalize_rect_against_bounds((960.0, 540.0, 960.0, 540.0), display),
            Rect {
                x: 0.5,
                y: 0.5,
                width: 0.5,
                height: 0.5,
            }
        );
    }

    #[test]
    fn clamps_a_window_straddling_the_left_hand_display_edge() {
        let display = (-1920.0, 0.0, 1920.0, 1080.0);
        assert_eq!(
            normalize_rect_against_bounds((-2120.0, -40.0, 400.0, 200.0), display),
            Rect {
                x: 0.0,
                y: 0.0,
                width: 200.0 / 1920.0,
                height: 160.0 / 1080.0,
            }
        );
    }

    #[test]
    fn a_zero_sized_display_yields_a_zero_rect() {
        assert_eq!(
            normalize_rect_against_bounds((10.0, 10.0, 100.0, 100.0), (0.0, 0.0, 0.0, 0.0)),
            Rect {
                x: 0.0,
                y: 0.0,
                width: 0.0,
                height: 0.0,
            }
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
    #[ignore = "needs an interactive desktop with visible windows"]
    fn display_bounds_and_visible_windows_live() {
        let displays = displays().expect("monitors");
        for display in displays {
            let bounds = display_bounds(display).expect("display bounds");
            assert!(bounds.width > 0.0 && bounds.height > 0.0);
            assert!(bounds.x.is_finite() && bounds.y.is_finite());
        }

        // Default deny: geometry is kept, identity is redacted.
        let policy = CapturePolicy::default();
        let windows = visible_windows(&policy).expect("visible windows");
        assert!(
            !windows.is_empty(),
            "at least one application window is on screen"
        );
        for window in &windows {
            assert!(window.rect.width > 0.0 && window.rect.height > 0.0);
            assert!(window.rect.x >= 0.0 && window.rect.y >= 0.0);
            assert!(window.rect.x + window.rect.width <= 1.000_001);
            assert!(window.rect.y + window.rect.height <= 1.000_001);
            assert!(window.app.is_none() && window.title.is_none());
        }

        // Allowing the running apps identifies at least one of the same windows.
        let allowed: Vec<String> = crate::process::running_apps()
            .into_iter()
            .map(|app| app.id)
            .collect();
        policy.set(allowed);
        let identified = visible_windows(&policy)
            .expect("visible windows")
            .into_iter()
            .filter(|window| window.app.is_some())
            .count();
        assert!(identified > 0, "a running app's window stays identified");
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
