//! The app and window the user is looking at.
//!
//! Windows has no bundle identifier: an app is identified by the executable path the foreground
//! window's process runs (`FocusedApp::id`). The friendly name comes from the executable's version
//! resource (`FileDescription`, e.g. "Google Chrome"), falling back to the file stem. Reading a
//! window title, the image path and the version resource never changes the user's state.
//!
//! `ApplicationFrameHost.exe` hosts UWP apps: the foreground window belongs to the frame host and
//! the real app is one of its child windows, so resolve the first child process that is not the
//! frame host itself.

use std::collections::HashMap;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr;
use std::time::{Duration, Instant};

use driver::{
    AppWindow, CapturePolicy, DriverError, Exclusion, FocusedApp, ProcessIdentity, ReadSource,
    Result, RunningApp, WindowId, read_source,
};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_INVALID_PARAMETER, FALSE, FILETIME, HANDLE, HWND, LPARAM, RECT, TRUE,
};
use windows::Win32::Storage::FileSystem::{
    GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW,
};
use windows::Win32::System::Threading::{
    GetProcessTimes, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    QueryFullProcessImageNameW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, EnumWindows, GW_OWNER, GWL_EXSTYLE, GWL_STYLE, GetClassNameW,
    GetForegroundWindow, GetWindow, GetWindowLongW, GetWindowRect, GetWindowTextLengthW,
    GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible,
    WS_EX_TOOLWINDOW, WS_POPUP,
};
use windows::core::{BOOL, HRESULT, PCWSTR, PWSTR};

const FRAME_HOST: &str = "ApplicationFrameHost.exe";

pub(crate) fn focused_app() -> Result<FocusedApp> {
    // SAFETY: no arguments; returns the current foreground window or null.
    let window = unsafe { GetForegroundWindow() };
    if window.0.is_null() {
        return Err(os("focused_app", "no foreground window".into()));
    }
    focused_app_at(window)
}

/// The first visible app window behind Tweakie's own, in Z-order (#605): what the user was in
/// before focus returned to the panel.
pub(crate) fn app_behind_own() -> Result<FocusedApp> {
    let mut search = BehindSearch {
        own: std::process::id(),
        found: None,
    };
    // SAFETY: the callback only touches `search` during this synchronous enumeration.
    let _ = unsafe {
        EnumWindows(
            Some(collect_behind),
            LPARAM(&mut search as *mut BehindSearch as isize),
        )
    };
    match search.found {
        Some(window) => focused_app_at(window),
        None => Err(os("app_behind_own", "no app window behind Tweakie".into())),
    }
}

struct BehindSearch {
    own: u32,
    found: Option<HWND>,
}

unsafe extern "system" fn collect_behind(window: HWND, param: LPARAM) -> BOOL {
    // SAFETY: `app_behind_own` passes a live `BehindSearch` that outlives the synchronous
    // enumeration.
    let search = unsafe { &mut *(param.0 as *mut BehindSearch) };
    // SAFETY: plain state queries on the enumerated window; no borrowed state.
    if !unsafe { IsWindowVisible(window) }.as_bool() || unsafe { IsIconic(window) }.as_bool() {
        return BOOL(1);
    }
    let owner = window_owner(window);
    if owner == 0 || owner == search.own {
        return BOOL(1);
    }
    let style = unsafe { GetWindowLongW(window, GWL_EXSTYLE) } as u32;
    if style & WS_EX_TOOLWINDOW.0 != 0
        || crate::screen::is_system_window(window)
        || crate::screen::is_cloaked(window)
    {
        return BOOL(1);
    }
    // An owned popup (a dialog or helper of another window) and a window under the app-size
    // floor are not the app behind the panel. `GetWindow` returns `Err` when the owner is NULL,
    // so only an existing owner counts as owned.
    // SAFETY: plain query on the enumerated window; no borrowed state.
    let owned = unsafe { GetWindow(window, GW_OWNER) }.is_ok_and(|owner| !owner.0.is_null());
    if owned || !crate::screen::is_app_sized(window) {
        return BOOL(1);
    }
    search.found = Some(window);
    BOOL(0)
}

fn focused_app_at(window: HWND) -> Result<FocusedApp> {
    let title = window_title(window);
    let display = crate::screen::window_display(window);
    let mut foreground_pid = 0u32;
    // SAFETY: `foreground_pid` is a valid out-pointer; the return value is the thread id.
    unsafe { GetWindowThreadProcessId(window, Some(&mut foreground_pid)) };
    if foreground_pid == 0 {
        return Ok(FocusedApp {
            window_title: title,
            display,
            ..Default::default()
        });
    }

    // UWP apps are hosted by ApplicationFrameHost.exe; the real app is a child process. A frame
    // host whose hosted app cannot be resolved is not the app: report no identity so the capture
    // fails closed against a non-empty excluded list (#164).
    let foreground_path = exe_path(foreground_pid);
    let hosted = if foreground_path.as_deref().is_some_and(is_frame_host) {
        hosted_pid(window, foreground_pid)
    } else {
        None
    };
    let Some(pid) = app_process(foreground_pid, foreground_path.as_deref(), hosted) else {
        // No name or id (so a non-empty excluded list fails closed), but keep the window's
        // process: the selection can still be bound to it and tails can tell when it leaves.
        return Ok(FocusedApp {
            pid: Some(foreground_pid),
            window_title: title,
            display,
            window: live_window(window, foreground_pid, foreground_pid),
            ..Default::default()
        });
    };
    let path = if pid == foreground_pid {
        foreground_path
    } else {
        exe_path(pid)
    };

    // A denied process (for example an elevated app) still gives a useful pid and title. Keep them
    // instead of failing the whole capture.
    let Some(path) = path else {
        return Ok(FocusedApp {
            pid: Some(pid),
            window_title: title,
            display,
            window: live_window(window, foreground_pid, pid),
            ..Default::default()
        });
    };

    Ok(FocusedApp {
        name: display_name(&path),
        id: Some(path.to_string_lossy().into_owned()),
        pid: Some(pid),
        window_title: title,
        document_path: None,
        display,
        window: live_window(window, foreground_pid, pid),
    })
}

/// The window id a live handle may keep. A UWP app is hosted by `ApplicationFrameHost.exe`, so
/// the foreground window belongs to the frame host while `pid` is the hosted app; an owner check
/// could never accept that window. Such a handle keeps no window and validates by pid and
/// creation stamp instead (#226).
fn live_window(window: HWND, foreground_pid: u32, pid: u32) -> Option<WindowId> {
    (pid != 0 && pid == foreground_pid).then_some(WindowId(window.0 as usize as u64))
}

/// The process that owns a top-level window, before UWP host resolution. Zero when the window is
/// gone or unreadable.
pub(crate) fn window_owner(window: HWND) -> u32 {
    let mut pid = 0u32;
    // SAFETY: `pid` is a valid out-pointer.
    unsafe { GetWindowThreadProcessId(window, Some(&mut pid)) };
    pid
}

/// The text of a top-level window. Empty titles are `None`, not an error.
pub(crate) fn window_title(window: HWND) -> Option<String> {
    // SAFETY: no borrowed state; reads the length from the window's owning process.
    let length = unsafe { GetWindowTextLengthW(window) };
    if length <= 0 {
        return None;
    }
    // A title is model-facing evidence, so its size is bounded before it is read.
    let length = length.min(driver::MAX_WINDOW_TITLE_CHARS as i32);
    let mut buffer = vec![0u16; length as usize + 1];
    // SAFETY: `buffer` has room for `length + 1` UTF-16 code units.
    let copied = unsafe { GetWindowTextW(window, &mut buffer) };
    if copied <= 0 {
        return None;
    }
    let title = String::from_utf16_lossy(&buffer[..copied as usize]);
    (!title.trim().is_empty()).then_some(title)
}

/// The foreground window to read for `ui_tree` or `text_caret`. `Ok(None)` when there is no
/// foreground window. Unidentified and unallowed apps are refused (#177). When `expected_pid` is
/// set, a foreground window from another process is refused too: the caller's context names an
/// app, and reading a window the user switched to in between would return the wrong app's text
/// (#240). A capture binding (`expected_window`) lets the read continue while Tweakie's own
/// panel is frontmost (#418). `operation` names the refused driver call in the error.
pub(crate) fn foreground_checked_window(
    policy: &CapturePolicy,
    expected_pid: Option<u32>,
    expected_window: Option<WindowId>,
    expected_started_at: Option<u64>,
    operation: &'static str,
) -> Result<Option<HWND>> {
    // SAFETY: no arguments; returns the current foreground window or null.
    let window = unsafe { GetForegroundWindow() };
    if window.0.is_null() {
        return Ok(None);
    }
    let (pid, path) = window_app(window);
    let id = path.map(|path| path.to_string_lossy().into_owned());
    // The pid check comes first inside `exclusion_parts`, so Tweakie's own panel is recognized
    // as `Self` even if its window cannot be identified.
    let exclusion = policy.exclusion_parts(id.as_deref(), Some(pid));
    if exclusion == Exclusion::Denied && id.is_none() {
        return Err(os(
            operation,
            "the foreground app could not be identified".into(),
        ));
    }
    match read_source(exclusion, pid, expected_pid, expected_window, operation)? {
        ReadSource::Foreground => Ok(Some(window)),
        ReadSource::Bound(bound) => {
            verify_bound_window(bound, expected_pid, expected_started_at, operation)?;
            Ok(Some(HWND(bound.0 as usize as *mut core::ffi::c_void)))
        }
    }
}

/// Re-check the capture binding before reading its window: the window must still exist and belong
/// to the expected pid, and the process creation stamp must still match when both are known.
pub(crate) fn verify_bound_window(
    window: WindowId,
    expected_pid: Option<u32>,
    expected_started_at: Option<u64>,
    operation: &'static str,
) -> Result<()> {
    let Some(pid) = expected_pid else {
        return Err(DriverError::Skipped {
            operation,
            message: "the read has no bound process".into(),
        });
    };
    if !window_alive(window, pid) {
        return Err(DriverError::Expired {
            operation,
            message: "the bound window was closed before the accessibility read".into(),
        });
    }
    if let Some(expected) = expected_started_at {
        match process_identity(pid) {
            Ok(Some(identity)) if identity.started_at == Some(expected) => {}
            Ok(_) => {
                return Err(DriverError::Expired {
                    operation,
                    message: "the bound process is gone or its pid was reused".into(),
                });
            }
            // The window still belongs to the pid; an unreadable process only loses the
            // reuse check, not the window binding.
            Err(_) => {}
        }
    }
    Ok(())
}

/// The window for a UI Automation tree read. A foreground read checks the window in front; a
/// background read opens the bound window directly, after the same policy, pause and binding
/// checks, so another app being in front neither hides nor swaps the window.
pub(crate) fn ui_tree_window(
    policy: &CapturePolicy,
    request: &driver::UiTreeRequest,
) -> Result<Option<HWND>> {
    if !request.allow_background {
        return foreground_checked_window(
            policy,
            request.expected_pid,
            request.expected_window,
            request.expected_started_at,
            "ui_tree",
        );
    }
    let Some(window) = request.expected_window else {
        return Err(DriverError::Skipped {
            operation: "ui_tree",
            message: "a background read needs the bound window".into(),
        });
    };
    let Some(pid) = request.expected_pid else {
        return Err(DriverError::Skipped {
            operation: "ui_tree",
            message: "the read has no bound process".into(),
        });
    };
    verify_bound_window(window, Some(pid), request.expected_started_at, "ui_tree")?;
    if let Some(reason) = crate::pause::pause()? {
        return Err(DriverError::Skipped {
            operation: "ui_tree",
            message: format!("the session is paused ({reason:?})"),
        });
    }
    // The binding names the app process; its path is the policy key, as in `focused_app`.
    let id = exe_path(pid).map(|path| path.to_string_lossy().into_owned());
    if policy.exclusion_parts(id.as_deref(), Some(pid)) != Exclusion::Allowed {
        // Policy refused: a failure, not the "nothing to do" a skip means (matches `popup_tree`).
        return Err(DriverError::Os {
            operation: "ui_tree",
            message: "the app is not in the capture allowlist".into(),
        });
    }
    Ok(Some(HWND(window.0 as usize as *mut core::ffi::c_void)))
}

const MENU_POLL: Duration = Duration::from_millis(25);

/// The menu window the app opened from `owner`: exactly one visible top-level window of `pid`
/// that is a classic `#32768` menu, a framework popup class (WinForms, WPF, WinUI), or a
/// `WS_POPUP` window owned by `owner`, and was not visible before the action (`before`). Polls
/// until `wait` elapses, because a provider creates the menu after the invoke returns; none by
/// the deadline is `Expired`, several are `Ambiguous`.
///
/// The tree is only read once a window is found; the caller rejects one with no menu role.
pub(crate) fn menu_window(
    pid: u32,
    owner: HWND,
    wait: Duration,
    before: &[WindowId],
) -> Result<WindowId> {
    let deadline = Instant::now() + wait;
    loop {
        let found: Vec<WindowId> = popup_windows(pid, owner)
            .into_iter()
            .filter(|window| !before.contains(window))
            .collect();
        match found.as_slice() {
            [window] => return Ok(*window),
            [] if Instant::now() >= deadline => {
                return Err(DriverError::Expired {
                    operation: "popup_tree",
                    message: "the app opened no menu window after the action".into(),
                });
            }
            [] => std::thread::sleep(MENU_POLL),
            _ => {
                return Err(DriverError::Ambiguous {
                    operation: "popup_tree",
                    message: "the app has more than one open menu window".into(),
                });
            }
        }
    }
}

/// The popup windows of `pid` visible now, in the same shape `menu_window` accepts. Sampled
/// before an action so its read can exclude windows that were already open.
pub(crate) fn popup_windows(pid: u32, owner: HWND) -> Vec<WindowId> {
    let mut search = MenuSearch {
        pid,
        owner,
        found: Vec::new(),
    };
    // SAFETY: the callback only touches `search` during this synchronous call.
    unsafe {
        let _ = EnumWindows(
            Some(find_menu),
            LPARAM(&mut search as *mut MenuSearch as isize),
        );
    }
    search.found
}

struct MenuSearch {
    pid: u32,
    owner: HWND,
    found: Vec<WindowId>,
}

unsafe extern "system" fn find_menu(window: HWND, param: LPARAM) -> BOOL {
    // SAFETY: `param` is the pointer to `MenuSearch` passed to EnumWindows above.
    let search = unsafe { &mut *(param.0 as *mut MenuSearch) };
    if window == search.owner {
        return TRUE;
    }
    let mut pid = 0u32;
    // SAFETY: `pid` is a valid out-pointer.
    unsafe { GetWindowThreadProcessId(window, Some(&mut pid)) };
    if pid != search.pid {
        return TRUE;
    }
    // SAFETY: plain state query; no borrowed state. A hidden or minimized menu is not open.
    if !unsafe { IsWindowVisible(window) }.as_bool() {
        return TRUE;
    }
    let Some(class) = window_class(window) else {
        return TRUE;
    };
    if class.eq_ignore_ascii_case("tooltips_class32") {
        return TRUE;
    }
    // SAFETY: plain state queries; a stale handle is a value, not a dereference.
    let style = unsafe { GetWindowLongW(window, GWL_STYLE) } as u32;
    let popup = style & WS_POPUP.0 != 0;
    let owned = unsafe { GetWindow(window, GW_OWNER) }.is_ok_and(|owner| owner == search.owner);
    let framework_popup = class.starts_with("WindowsForms10.Window")
        || class.starts_with("HwndWrapper[")
        || class.starts_with("Microsoft.UI.Content.PopupWindow");
    if popup && (class == "#32768" || owned || framework_popup) {
        search.found.push(WindowId(window.0 as usize as u64));
    }
    TRUE
}

fn window_class(window: HWND) -> Option<String> {
    let mut buffer = [0u16; 256];
    // SAFETY: `buffer` has room for 256 UTF-16 code units; the API writes at most that many.
    let length = unsafe { GetClassNameW(window, &mut buffer) };
    (length > 0).then(|| String::from_utf16_lossy(&buffer[..length as usize]))
}

/// The visible top-level windows `pid` owns, each with its title and whether it is in front.
/// Read-only: it never shows, raises or focuses a window, and tool windows are left out.
pub(crate) fn app_windows(pid: u32) -> Vec<AppWindow> {
    let mut search = AppWindows {
        pid,
        // SAFETY: no arguments; returns the current foreground window or null.
        foreground: unsafe { GetForegroundWindow() },
        found: Vec::new(),
    };
    // SAFETY: the callback only touches `search` during this synchronous call.
    unsafe {
        let _ = EnumWindows(
            Some(find_app_window),
            LPARAM(&mut search as *mut AppWindows as isize),
        );
    }
    search.found
}

struct AppWindows {
    pid: u32,
    foreground: HWND,
    found: Vec<AppWindow>,
}

unsafe extern "system" fn find_app_window(window: HWND, param: LPARAM) -> BOOL {
    // SAFETY: `param` is the pointer to `AppWindows` passed to EnumWindows above.
    let search = unsafe { &mut *(param.0 as *mut AppWindows) };
    let mut pid = 0u32;
    // SAFETY: `pid` is a valid out-pointer.
    unsafe { GetWindowThreadProcessId(window, Some(&mut pid)) };
    if pid != search.pid {
        return TRUE;
    }
    // SAFETY: plain state query; no borrowed state. Minimized windows stay visible.
    if !unsafe { IsWindowVisible(window) }.as_bool() {
        return TRUE;
    }
    // SAFETY: plain state query; a stale handle is a value, not a dereference.
    let style = unsafe { GetWindowLongW(window, GWL_EXSTYLE) } as u32;
    if style & WS_EX_TOOLWINDOW.0 != 0 {
        return TRUE;
    }
    search.found.push(AppWindow {
        window: WindowId(window.0 as usize as u64),
        title: window_title(window),
        exists: true,
        foreground: window == search.foreground,
    });
    TRUE
}

/// The apps running now: every visible top-level window's owner, including minimized windows,
/// by executable path, with its window count. Tweakie itself and tool windows are not listed.
pub(crate) fn running_apps() -> Vec<RunningApp> {
    let mut search = Running {
        own: std::process::id(),
        apps: HashMap::new(),
    };
    // SAFETY: the callback only touches `search` during this synchronous call.
    unsafe {
        let _ = EnumWindows(
            Some(find_running),
            LPARAM(&mut search as *mut Running as isize),
        );
    }
    let mut apps: Vec<RunningApp> = search.apps.into_values().collect();
    apps.sort_by(|a, b| {
        a.label
            .to_lowercase()
            .cmp(&b.label.to_lowercase())
            .then_with(|| a.id.cmp(&b.id))
    });
    apps
}

struct Running {
    own: u32,
    apps: HashMap<String, RunningApp>,
}

unsafe extern "system" fn find_running(window: HWND, param: LPARAM) -> BOOL {
    // SAFETY: `param` is the pointer to `Running` passed to EnumWindows above.
    let search = unsafe { &mut *(param.0 as *mut Running) };
    // SAFETY: plain state query; no borrowed state. Minimized apps stay in the permission list.
    if !unsafe { IsWindowVisible(window) }.as_bool() {
        return TRUE;
    }
    let style = unsafe { GetWindowLongW(window, GWL_EXSTYLE) } as u32;
    if style & WS_EX_TOOLWINDOW.0 != 0 {
        return TRUE;
    }
    let (pid, path) = window_app(window);
    let Some(path) = path else {
        return TRUE;
    };
    if pid == 0 || pid == search.own {
        return TRUE;
    }
    let id = path.to_string_lossy().into_owned();
    // The display name (a registry lookup) is read only when the app is first seen, not again
    // for each of its windows.
    let entry = search.apps.entry(id.clone()).or_insert_with(|| {
        let label = display_name(&path).unwrap_or_else(|| {
            path.file_name()
                .and_then(|name| name.to_str())
                .unwrap_or(&id)
                .to_owned()
        });
        RunningApp {
            id: id.clone(),
            label,
            windows: Some(0),
        }
    });
    entry.windows = Some(entry.windows.unwrap_or(0) + 1);
    TRUE
}

/// The application that owns a top-level window: its process id and image path. A UWP window is
/// hosted by `ApplicationFrameHost.exe`; the returned id and path are the hosted app's. A frame
/// host whose hosted app cannot be resolved is not the app, so the window is unidentified rather
/// than named after the frame host (#164).
pub(crate) fn window_app(window: HWND) -> (u32, Option<PathBuf>) {
    let mut pid = 0u32;
    // SAFETY: `pid` is a valid out-pointer.
    unsafe { GetWindowThreadProcessId(window, Some(&mut pid)) };
    if pid == 0 {
        return (0, None);
    }
    let path = exe_path(pid);
    let hosted = if path.as_deref().is_some_and(is_frame_host) {
        hosted_pid(window, pid)
    } else {
        None
    };
    let Some(app_pid) = app_process(pid, path.as_deref(), hosted) else {
        return (0, None);
    };
    (
        app_pid,
        if app_pid == pid {
            path
        } else {
            exe_path(app_pid)
        },
    )
}

/// The process that names the app in a window owned by `owner`: the owner itself, or the hosted
/// app when the owner is the UWP frame host. `None` when the owner is the frame host and the
/// hosted app cannot be resolved: the frame host is not the app, and reporting it would let a
/// listed app through the excluded list (#164).
fn app_process(owner: u32, owner_path: Option<&Path>, hosted: Option<u32>) -> Option<u32> {
    match owner_path {
        Some(path) if is_frame_host(path) => hosted,
        _ => Some(owner),
    }
}

/// The first child process of `parent` that is not `frame_pid` and whose image path is readable.
pub(crate) fn hosted_pid(parent: HWND, frame_pid: u32) -> Option<u32> {
    let mut search = Hosted {
        frame_pid,
        found: None,
    };
    // SAFETY: the callback only touches `search` during this synchronous call, and the pointer is
    // valid for the duration of EnumChildWindows.
    unsafe {
        let _ = EnumChildWindows(
            Some(parent),
            Some(find_hosted),
            LPARAM(&mut search as *mut Hosted as isize),
        );
    }
    search.found
}

struct Hosted {
    frame_pid: u32,
    found: Option<u32>,
}

unsafe extern "system" fn find_hosted(window: HWND, param: LPARAM) -> BOOL {
    // SAFETY: `param` is the pointer to `Hosted` passed to EnumChildWindows above.
    let search = unsafe { &mut *(param.0 as *mut Hosted) };
    let mut pid = 0u32;
    // SAFETY: `pid` is a valid out-pointer.
    unsafe { GetWindowThreadProcessId(window, Some(&mut pid)) };
    if pid != 0 && pid != search.frame_pid && exe_path(pid).is_some() {
        search.found = Some(pid);
        return FALSE;
    }
    TRUE
}

/// The executable path of a process, if it can be opened.
pub(crate) fn exe_path(pid: u32) -> Option<PathBuf> {
    // SAFETY: asks for query access to a pid; the returned handle is owned by `Handle`.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let handle = Handle(handle);

    let mut buffer = [0u16; 32_768];
    let mut length = buffer.len() as u32;
    // SAFETY: the buffer and length are valid; the API writes at most `length` code units.
    unsafe {
        QueryFullProcessImageNameW(
            handle.0,
            PROCESS_NAME_WIN32,
            PWSTR(buffer.as_mut_ptr()),
            &mut length,
        )
    }
    .ok()?;

    let path = String::from_utf16_lossy(&buffer[..length as usize]);
    (!path.is_empty()).then(|| PathBuf::from(path))
}

/// The process's creation stamp, for a live reader handle (#226). `Ok(None)` means no process has
/// this pid; an access or query failure is an `Os` error so validation reports `unverified`
/// instead of telling the reader the (still running) app is gone. `started_at` stays `None` when
/// the OS reports no creation time.
pub(crate) fn process_identity(pid: u32) -> Result<Option<ProcessIdentity>> {
    // SAFETY: asks for query access to a pid; the returned handle is owned by `Handle`.
    let handle = match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
        Ok(handle) => Handle(handle),
        // The only "this pid has no process" answer OpenProcess gives.
        Err(error) if error.code() == HRESULT::from_win32(ERROR_INVALID_PARAMETER.0) => {
            return Ok(None);
        }
        Err(error) => {
            return Err(os(
                "process_identity",
                format!("cannot open pid {pid}: {error}"),
            ));
        }
    };

    let mut created = FILETIME::default();
    let mut exited = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: the four out-pointers are valid for the duration of the call.
    unsafe { GetProcessTimes(handle.0, &mut created, &mut exited, &mut kernel, &mut user) }
        .map_err(|error| {
            os(
                "process_identity",
                format!("cannot read the times of pid {pid}: {error}"),
            )
        })?;
    // A terminated process object can still be opened while another handle (the shell, a crash
    // handler, a debugger) keeps it alive. A non-zero exit time means the pid names a process
    // that already ended, even though `OpenProcess` succeeded (#226 review).
    let exit_ticks = ((exited.dwHighDateTime as u64) << 32) | exited.dwLowDateTime as u64;
    if exit_ticks != 0 {
        return Ok(None);
    }
    let ticks = ((created.dwHighDateTime as u64) << 32) | created.dwLowDateTime as u64;
    Ok(Some(ProcessIdentity {
        pid,
        started_at: (ticks != 0).then_some(ticks),
    }))
}

/// Whether the window still exists and still belongs to `pid`. Windows recycles window ids, so
/// existence alone could accept another app's window that received a freed id; the owner check
/// rejects that (#226 review). Never touches the window beyond these two queries.
pub(crate) fn window_alive(window: WindowId, pid: u32) -> bool {
    let hwnd = HWND(window.0 as usize as *mut core::ffi::c_void);
    // SAFETY: no arguments; a stale handle is a value, not a dereference.
    if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
        return false;
    }
    let mut owner = 0u32;
    // SAFETY: `owner` is a valid out-pointer.
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut owner)) };
    owner == pid
}

/// Closes a process handle on every path.
struct Handle(HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: this handle came from OpenProcess and is closed exactly once.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// The file name of a process's executable, used to recognize browsers.
pub(crate) fn exe_name(pid: u32) -> Option<String> {
    exe_path(pid)?
        .file_name()
        .and_then(|name| name.to_str())
        .map(str::to_string)
}

/// The visible, titled top-level window of `pid`: the foreground one when it matches, otherwise the
/// largest. Returns `None` when the app has no such window (a tray-only or hidden process).
pub(crate) fn window_for_process(pid: u32) -> Option<HWND> {
    // SAFETY: no arguments; returns the current foreground window or null.
    let foreground = unsafe { GetForegroundWindow() };
    let mut foreground_pid = 0u32;
    // SAFETY: `foreground_pid` is a valid out-pointer.
    unsafe { GetWindowThreadProcessId(foreground, Some(&mut foreground_pid)) };
    if foreground_pid == pid && is_visible_with_title(foreground) {
        return Some(foreground);
    }

    let mut search = WindowSearch { pid, best: None };
    // SAFETY: the callback only touches `search` during this synchronous call.
    unsafe {
        let _ = EnumWindows(
            Some(find_window),
            LPARAM(&mut search as *mut WindowSearch as isize),
        );
    }
    search.best.map(|(window, _)| window)
}

struct WindowSearch {
    pid: u32,
    best: Option<(HWND, i64)>,
}

unsafe extern "system" fn find_window(window: HWND, param: LPARAM) -> BOOL {
    // SAFETY: `param` is the pointer to `WindowSearch` passed to EnumWindows above.
    let search = unsafe { &mut *(param.0 as *mut WindowSearch) };
    let mut pid = 0u32;
    // SAFETY: `pid` is a valid out-pointer.
    unsafe { GetWindowThreadProcessId(window, Some(&mut pid)) };
    if pid != search.pid || !is_visible_with_title(window) {
        return TRUE;
    }

    let mut rect = RECT::default();
    // SAFETY: `rect` is a valid out-pointer.
    if unsafe { GetWindowRect(window, &mut rect) }.is_err() {
        return TRUE;
    }
    let area = i64::from(rect.right - rect.left) * i64::from(rect.bottom - rect.top);
    if search.best.is_none_or(|(_, best)| area > best) {
        search.best = Some((window, area));
    }
    TRUE
}

fn is_visible_with_title(window: HWND) -> bool {
    // SAFETY: plain state queries; no borrowed state.
    unsafe { IsWindowVisible(window) }.as_bool() && window_title(window).is_some()
}

/// The executable's friendly name from its version resource, falling back to the file stem.
pub(crate) fn display_name(path: &Path) -> Option<String> {
    version_description(path).or_else(|| fallback_name(path))
}

fn fallback_name(path: &Path) -> Option<String> {
    path.file_stem()
        .and_then(|stem| stem.to_str())
        .filter(|stem| !stem.is_empty())
        .map(str::to_string)
}

fn version_description(path: &Path) -> Option<String> {
    let path = wide(path.as_os_str().encode_wide());
    // SAFETY: `path` is NUL-terminated; no handle is returned for the size query.
    let size = unsafe { GetFileVersionInfoSizeW(PCWSTR(path.as_ptr()), None) };
    if size == 0 {
        return None;
    }

    let mut data = vec![0u8; size as usize];
    // SAFETY: `data` is exactly `size` bytes, as the API requires.
    unsafe { GetFileVersionInfoW(PCWSTR(path.as_ptr()), None, size, data.as_mut_ptr().cast()) }
        .ok()?;

    let block = translation(&data)?;
    let key = wide(
        format!(
            "\\StringFileInfo\\{:04x}{:04x}\\FileDescription",
            block & 0xffff,
            (block >> 16) & 0xffff
        )
        .encode_utf16(),
    );
    let mut value = ptr::null_mut();
    let mut characters = 0u32;
    // SAFETY: `data` is the version block from above and `key` is NUL-terminated. The API returns a
    // pointer into `data`, which outlives the copied string below.
    let ok = unsafe {
        VerQueryValueW(
            data.as_ptr().cast(),
            PCWSTR(key.as_ptr()),
            &mut value,
            &mut characters,
        )
    };
    if !ok.as_bool() || value.is_null() || characters == 0 {
        return None;
    }
    // SAFETY: the API reported `characters` UTF-16 code units at `value`, inside `data`.
    let text = unsafe { std::slice::from_raw_parts(value.cast::<u16>(), characters as usize) };
    let text = String::from_utf16_lossy(text);
    let text = text.trim_end_matches('\0').trim();
    (!text.is_empty()).then(|| text.to_string())
}

/// The first translation (language, code page) in `\\VarFileInfo\\Translation`.
fn translation(data: &[u8]) -> Option<u32> {
    let key = wide("\\VarFileInfo\\Translation".encode_utf16());
    let mut value = ptr::null_mut();
    let mut length = 0u32;
    // SAFETY: `data` is a version block and `key` is NUL-terminated; the returned pointer is into
    // `data`.
    let ok = unsafe {
        VerQueryValueW(
            data.as_ptr().cast(),
            PCWSTR(key.as_ptr()),
            &mut value,
            &mut length,
        )
    };
    if !ok.as_bool() || value.is_null() || length < 4 {
        return None;
    }
    // SAFETY: at least one translation (a DWORD) is present, as `length` counts bytes here.
    Some(unsafe { *(value.cast::<u32>()) })
}

fn wide(units: impl IntoIterator<Item = u16>) -> Vec<u16> {
    units.into_iter().chain(std::iter::once(0)).collect()
}

pub(crate) fn is_frame_host(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case(FRAME_HOST))
}

fn os(operation: &'static str, message: String) -> DriverError {
    DriverError::Os { operation, message }
}

#[cfg(test)]
mod tests {
    use windows::Win32::UI::WindowsAndMessaging::GetShellWindow;

    use super::*;

    #[test]
    fn falls_back_to_the_file_stem() {
        assert_eq!(
            fallback_name(Path::new("C:\\Program Files\\Google\\Chrome\\chrome.exe")).as_deref(),
            Some("chrome")
        );
        assert_eq!(
            fallback_name(Path::new("C:\\Windows\\notepad.exe")).as_deref(),
            Some("notepad")
        );
    }

    #[test]
    fn recognizes_the_uwp_frame_host() {
        assert!(is_frame_host(Path::new(
            "C:\\Windows\\System32\\ApplicationFrameHost.exe"
        )));
        assert!(is_frame_host(Path::new(
            "c:\\windows\\system32\\applicationframehost.EXE"
        )));
        assert!(!is_frame_host(Path::new(
            "C:\\Windows\\System32\\notepad.exe"
        )));
    }

    #[test]
    fn an_unresolved_uwp_app_is_not_its_frame_host() {
        let frame = Path::new("C:\\Windows\\System32\\ApplicationFrameHost.exe");
        // The hosted app could not be resolved: no identity, so a non-empty list fails closed
        // instead of matching the frame host and reading the hosted app's window.
        assert_eq!(app_process(10, Some(frame), None), None);
        assert_eq!(app_process(10, Some(frame), Some(20)), Some(20));

        // An ordinary app names itself, and an unreadable path is still its own process.
        assert_eq!(
            app_process(10, Some(Path::new("C:\\Program Files\\App\\app.exe")), None),
            Some(10)
        );
        assert_eq!(app_process(10, None, None), Some(10));
    }

    #[test]
    #[ignore = "needs an interactive desktop with a foreground window"]
    fn focused_app_live() {
        let app = focused_app().expect("focused app");
        println!("{app:?}");
        assert!(app.pid.is_some());
        assert!(app.window.is_some());
    }

    #[test]
    fn process_identity_reads_the_current_process_creation_stamp() {
        let pid = std::process::id();
        let identity = process_identity(pid)
            .expect("the test's own process")
            .expect("a live pid");
        assert_eq!(identity.pid, pid);
        assert!(identity.started_at.is_some(), "creation stamp");
        // A second read returns the same stamp, so reuse would be detected by inequality.
        assert_eq!(process_identity(pid).unwrap(), Some(identity));
    }

    #[test]
    fn an_absent_pid_and_a_zero_window_are_reported_as_gone() {
        assert_eq!(process_identity(0).unwrap(), None);
        assert!(!window_alive(WindowId(0), 0));
    }

    #[test]
    fn a_hosted_app_does_not_keep_the_frame_host_window() {
        let window = HWND(42usize as *mut core::ffi::c_void);
        assert_eq!(live_window(window, 100, 100), Some(WindowId(42)));
        // UWP: the foreground window belongs to ApplicationFrameHost.exe, not the hosted app.
        assert_eq!(live_window(window, 100, 200), None);
    }

    #[test]
    fn an_exited_process_kept_open_by_a_handle_is_reported_as_gone() {
        let mut child = std::process::Command::new("cmd")
            .args(["/C", "exit", "0"])
            .spawn()
            .expect("spawn a short-lived child");
        let pid = child.id();
        child.wait().expect("the child exits");
        // `child` still owns the process handle, so `OpenProcess` can succeed after exit; the
        // exit time must still make the identity absent.
        assert_eq!(process_identity(pid).unwrap(), None);
        drop(child);
    }

    #[test]
    fn a_window_must_still_belong_to_the_handle_pid() {
        // The shell window has a stable owner; a wrong pid must not validate it.
        let window = unsafe { GetShellWindow() };
        if window.0.is_null() {
            return;
        }
        let mut owner = 0u32;
        unsafe { GetWindowThreadProcessId(window, Some(&mut owner)) };
        if owner == 0 {
            return;
        }
        let window = WindowId(window.0 as usize as u64);
        assert!(window_alive(window, owner));
        assert!(!window_alive(window, owner.wrapping_add(1)));
    }
}
