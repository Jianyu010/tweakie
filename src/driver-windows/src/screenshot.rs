//! One-shot monitor capture with Windows.Graphics.Capture.
//!
//! The frame comes from a free-threaded `Direct3D11CaptureFramePool`, polled with
//! `TryGetNextFrame`, so capture works from any thread without a dispatcher queue. The GPU texture
//! is copied to a staging texture, read as BGRA, converted to RGB, scaled so the long edge is at
//! most `ScreenshotRequest::max_dimension` (never upscaled), and encoded as JPEG at quality 80,
//! matching macOS. A `ScreenshotRequest::cursor_crop` is taken from the same full-resolution
//! frame, so one capture yields both images (ADR-0003).
//!
//! Tweakie's own windows are marked `WDA_EXCLUDEFROMCAPTURE` before the capture. Since the
//! capture runs at submit, with the panel possibly in front (#605), any visible own window with
//! pixels that cannot be excluded (Windows before 10 2004) fails the capture: the panel is never
//! captured. A visible helper window with no area draws nothing and needs no affinity (#633).
//!
//! Hardware D3D11 comes first with a WARP fallback. `E_ACCESSDENIED` is a real permission block and
//! maps to `PermissionDenied`; every other failure is an `Os` note with a short message.

use std::collections::{HashMap, HashSet};
use std::mem::size_of;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use driver::{
    CapturePolicy, CursorCropRequest, DriverError, Permission, Result, Screenshot, ScreenshotCrop,
    ScreenshotRequest,
};
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{ExtendedColorType, RgbImage};
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem,
};
use windows::Graphics::DirectX::Direct3D11::{IDirect3DDevice, IDirect3DSurface};
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Foundation::{
    E_ACCESSDENIED, ERROR_SUCCESS, GetLastError, HMODULE, HWND, LPARAM, RECT, SetLastError, TRUE,
};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL, D3D_FEATURE_LEVEL_11_0,
    D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dwm::{
    DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DWMWA_SYSTEMBACKDROP_TYPE, DwmGetWindowAttribute,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{IDXGIAdapter, IDXGIDevice};
use windows::Win32::Graphics::Gdi::{GetWindowRgnBox, HMONITOR};
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GWL_EXSTYLE, GetWindowDisplayAffinity, GetWindowLongW, GetWindowRect,
    GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible, SetWindowDisplayAffinity,
    WDA_EXCLUDEFROMCAPTURE, WDA_NONE, WS_EX_LAYERED, WS_EX_NOREDIRECTIONBITMAP, WS_EX_TRANSPARENT,
};
use windows::core::{BOOL, Interface, factory};

use crate::{process, screen};

const JPEG_QUALITY: u8 = 80;
const FRAME_TIMEOUT: Duration = Duration::from_secs(2);
const FRAME_POLL: Duration = Duration::from_millis(16);
const FEATURE_LEVELS: [D3D_FEATURE_LEVEL; 2] = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
/// The opaque fill for an excluded app's visible pixels: a neutral dark grey.
const MASK: [u8; 3] = [32, 32, 32];

pub(crate) fn screenshot(
    request: &ScreenshotRequest,
    excluded: &CapturePolicy,
) -> Result<Screenshot> {
    if !excluded.allows_any() {
        return Err(os("screenshot", "no apps are allowed".into()));
    }
    let (monitor, monitor_rect) = screen::monitor_rect(request.display)
        .ok_or_else(|| os("screenshot", "no monitor to capture".into()))?;

    exclude_own_windows()?;
    ensure_winrt();

    // Snapshot the windows on both sides of the frame and mask both, so a window that closes or
    // appears between them is still covered. The residual race is a window that appears and
    // disappears entirely within the capture.
    let monitor_bounds = Bounds::from_rect(monitor_rect);
    // One cache for both snapshots: an app's image path and version resource is read once per
    // frame, not once per window and not twice. A UWP frame host's windows are the exception: they
    // share the host process but not the app, so the hosted app is resolved per window (#164 F9).
    let mut apps = AppCache::default();
    let before = window_states(monitor_bounds, excluded, &mut apps, None);
    let (rgb, width, height) = capture(monitor, request.include_cursor)?;
    let after = window_states(monitor_bounds, excluded, &mut apps, before.as_ref());
    let mut image = RgbImage::from_raw(width, height, rgb)
        .ok_or_else(|| os("screenshot", "capture produced an invalid buffer".into()))?;
    // Fill the excluded apps' visible pixels before any crop, so the full-resolution cursor crop
    // cannot contain them either.
    mask_excluded_windows(&mut image, monitor_bounds, [before, after]);
    // The crop comes from the full-resolution image, before the display is scaled down.
    let cursor_crop = optional_crop(&image, request.cursor_crop);
    let (out_width, out_height) = fit(width, height, request.max_dimension);
    let image = if (out_width, out_height) == (width, height) {
        image
    } else {
        image::imageops::resize(&image, out_width, out_height, FilterType::Triangle)
    };

    Ok(Screenshot {
        jpeg: encode_jpeg(&image)?,
        width: image.width(),
        height: image.height(),
        display: screen::display_id(monitor),
        cursor_crop,
    })
}

/// The requested crop, or `None` when it cannot be produced. A failed crop never costs the
/// screenshot: the capture degrades, it does not fail (the trait's contract).
fn optional_crop(image: &RgbImage, request: Option<CursorCropRequest>) -> Option<ScreenshotCrop> {
    request.and_then(|crop| crop_image(image, crop).ok())
}

/// A full-resolution crop around the requested point, from the captured display.
fn crop_image(image: &RgbImage, request: CursorCropRequest) -> Result<ScreenshotCrop> {
    let (width, height) = (image.width(), image.height());
    let (left, top, crop_width, crop_height) = crop_rect(width, height, request.at, request.size);
    if crop_width == 0 || crop_height == 0 {
        return Err(os("screenshot", "the display has no pixels to crop".into()));
    }
    let cropped = image::imageops::crop_imm(image, left, top, crop_width, crop_height).to_image();
    let fraction = |value: u32, whole: u32| f64::from(value) / f64::from(whole.max(1));
    Ok(ScreenshotCrop {
        jpeg: encode_jpeg(&cropped)?,
        region: (
            fraction(left, width),
            fraction(top, height),
            fraction(crop_width, width),
            fraction(crop_height, height),
        ),
    })
}

/// The pixel rectangle `(left, top, width, height)` of a crop centered on `at` (fractions of the
/// display), clamped to the image. Near an edge the crop moves inside instead of shrinking, so
/// it always has the requested size unless the display is smaller.
fn crop_rect(width: u32, height: u32, at: (f64, f64), size: (u32, u32)) -> (u32, u32, u32, u32) {
    if width == 0 || height == 0 {
        return (0, 0, 0, 0);
    }
    let crop_width = size.0.clamp(1, width);
    let crop_height = size.1.clamp(1, height);
    let left = crop_origin(at.0, width, crop_width);
    let top = crop_origin(at.1, height, crop_height);
    (left, top, crop_width, crop_height)
}

/// The first pixel of a `length`-pixel crop centered on `fraction` of `whole`, moved inside the
/// image at the edges.
fn crop_origin(fraction: f64, whole: u32, length: u32) -> u32 {
    let center = fraction.clamp(0.0, 1.0) * f64::from(whole);
    let origin = (center - f64::from(length) / 2.0).round();
    origin.clamp(0.0, f64::from(whole - length)) as u32
}

/// WinRT must be initialized on the calling thread. `S_FALSE` means it already was; an STA thread
/// is left as is, because the objects used here are agile.
fn ensure_winrt() {
    // SAFETY: initializes the calling thread's apartment; no borrowed state.
    unsafe {
        let _ = RoInitialize(RO_INIT_MULTITHREADED);
    }
}

/// Hide Tweakie's own top-level windows from capture. Fails when a visible own window with
/// capture area cannot be excluded (Windows before 10 2004), so the capture does not include the
/// panel (#605).
fn exclude_own_windows() -> Result<()> {
    let mut excluded = true;
    // SAFETY: the callback only reads window state and sets a display affinity on our own windows;
    // `excluded` outlives the enumeration.
    unsafe {
        let _ = EnumWindows(
            Some(exclude_window),
            LPARAM((&mut excluded as *mut bool) as isize),
        );
    }
    if !excluded {
        return Err(os(
            "screenshot",
            "own windows cannot be excluded from capture".into(),
        ));
    }
    Ok(())
}

/// Whether a visible own window has pixels to exclude: a non-empty rectangle. A visible helper
/// window with no area draws nothing — the console host's `PseudoConsoleWindow` is `WS_VISIBLE`
/// at 0×0 and rejects the display affinity — so its failure must not fail the exclusion of
/// Tweakie's real windows (#633).
fn has_capture_area(rect: &RECT) -> bool {
    rect.right > rect.left && rect.bottom > rect.top
}

/// Whether a live own window has capture area. A rectangle that cannot be read counts as
/// drawing, so a live window is never let through fail-open (#633).
unsafe fn has_pixels_now(window: HWND) -> bool {
    let mut rect = RECT::default();
    // SAFETY: `rect` is a valid out-pointer.
    match unsafe { GetWindowRect(window, &mut rect) } {
        Ok(()) => has_capture_area(&rect),
        Err(_) => true,
    }
}

unsafe extern "system" fn exclude_window(window: HWND, excluded: LPARAM) -> BOOL {
    let mut pid = 0u32;
    // SAFETY: `pid` is a valid out-pointer.
    unsafe { GetWindowThreadProcessId(window, Some(&mut pid)) };
    // SAFETY: plain state queries on a handle from EnumWindows. A destroyed handle draws
    // nothing and takes no affinity.
    if pid != std::process::id()
        || !unsafe { IsWindow(Some(window)) }.as_bool()
        || !unsafe { IsWindowVisible(window) }.as_bool()
    {
        return TRUE;
    }
    // Attempt the affinity for every visible own window, with or without area, so one that
    // gains area before the frame is captured is still excluded.
    // SAFETY: `excluded` points to the caller's live bool; older Windows builds do not
    // support this affinity.
    if unsafe { SetWindowDisplayAffinity(window, WDA_EXCLUDEFROMCAPTURE) }.is_err()
        && unsafe { has_pixels_now(window) }
    {
        // SAFETY: the pointer is the caller's `excluded` bool, live for the enumeration.
        if let Some(excluded) = unsafe { (excluded.0 as *mut bool).as_mut() } {
            *excluded = false;
        }
    }
    TRUE
}

/// One top-level window as seen around the frame: what to mask, and whether it can hide the
/// windows below it.
struct WindowState {
    /// The window handle, to pair the same window across the two snapshots.
    handle: isize,
    bounds: Bounds,
    hidden: bool,
    occluder: Option<Bounds>,
}

/// The visible top-level windows at one instant.
struct WindowSnapshot {
    states: Vec<WindowState>,
    /// A non-excluded window's geometry could not be read. It cannot be used as an occluder, so
    /// the mask falls back to every excluded window's full bounds instead of the whole frame.
    blind: bool,
}

/// App identities, resolved once per process for a frame (#164 F7). Reading the image path opens
/// the process, and `display_name` reads the executable's version resource; neither is repeated
/// per window or per snapshot.
///
/// The identity is cached by the *app's* process, not the window's owner. One
/// `ApplicationFrameHost.exe` hosts the windows of several UWP apps, so an identity shared under
/// the owner would name every hosted window after the first one seen and let an excluded one
/// through (#164 F9). The frame-host hop is therefore resolved per window; only the host's own
/// executable path is shared.
#[derive(Default)]
struct AppCache {
    /// Owner pid -> its executable path. `None` means the path could not be read, so the window
    /// cannot be ruled out.
    owners: HashMap<u32, Option<PathBuf>>,
    /// App pid -> stable id. `None` means the image path could not be read, so the window is
    /// always denied.
    apps: HashMap<u32, Option<String>>,
}

impl AppCache {
    /// The owning pid and whether the window's app is excluded. An owner that cannot be read is
    /// treated as excluded, because it cannot be ruled out.
    fn excluded(&mut self, window: HWND, policy: &CapturePolicy) -> (u32, bool) {
        let mut pid = 0u32;
        // SAFETY: `pid` is a valid out-pointer.
        unsafe { GetWindowThreadProcessId(window, Some(&mut pid)) };
        if pid == 0 {
            return (0, true);
        }
        let owner_path: &Option<PathBuf> = self
            .owners
            .entry(pid)
            .or_insert_with(|| process::exe_path(pid));
        let Some(path) = owner_path.as_deref() else {
            // The owner's image path could not be read: the window cannot be ruled out.
            return (pid, true);
        };
        // The frame host process is shared by every UWP app it hosts, so the hosted app is
        // resolved for this window rather than cached under the owner.
        let (app_pid, path) = if process::is_frame_host(path) {
            match process::hosted_pid(window, pid) {
                Some(app_pid) => (app_pid, None),
                None => return (0, true),
            }
        } else {
            (pid, Some(path))
        };
        let identity = self.apps.entry(app_pid).or_insert_with(|| {
            let path = path
                .map(Path::to_path_buf)
                .or_else(|| process::exe_path(app_pid))?;
            Some(path.to_string_lossy().into_owned())
        });
        match identity {
            Some(id) => (app_pid, policy.is_excluded_parts(Some(id), Some(app_pid))),
            None => (app_pid, true),
        }
    }
}

/// Snapshot the visible top-level windows before or after the capture.
///
/// Windows.Graphics.Capture has no per-window exclusion for another process, so the image is
/// cleaned after the capture and before any crop. EnumWindows lists top-level windows from the top
/// of the Z order down: a window is subtracted from the excluded windows already seen, then joins
/// the occluders for the windows below it. Layered, transparent, shaped, backdrop and unknown
/// windows are not treated as occluders (their pixels may let what is behind them show through).
///
/// `earlier` is the pre-frame snapshot for the post-frame walk, and `None` for the walk before
/// the frame.
///
/// `None` means an excluded (or unidentifiable) window's own geometry could not be read: only a
/// fully masked frame is safe. A non-excluded window whose geometry cannot be read does not blank
/// the frame; it only makes the mask distrust occluders (`WindowSnapshot::blind`), so the rest of
/// the screen is kept (#164 F6).
fn window_states(
    monitor: Bounds,
    excluded: &CapturePolicy,
    apps: &mut AppCache,
    earlier: Option<&WindowSnapshot>,
) -> Option<WindowSnapshot> {
    let mut windows: Vec<HWND> = Vec::new();
    // SAFETY: the callback only appends to `windows`, which outlives the enumeration.
    unsafe {
        let _ = EnumWindows(
            Some(collect_window),
            LPARAM(&mut windows as *mut Vec<HWND> as isize),
        );
    }

    let own_pid = std::process::id();
    let mut states = Vec::new();
    let mut blind = false;
    for window in windows {
        // SAFETY: plain state queries on a handle from EnumWindows.
        if !unsafe { IsWindowVisible(window) }.as_bool()
            || unsafe { IsIconic(window) }.as_bool()
            || is_cloaked(window)
        {
            continue;
        }
        let (pid, hidden) = apps.excluded(window, excluded);
        if pid == own_pid {
            // Tweakie's windows are left out of the capture, so they neither need masking nor
            // occlude anything in the resulting image.
            continue;
        }
        let Some(bounds) = window_bounds(window).map(|bounds| bounds.clipped(monitor)) else {
            // A handle that no longer names a window was destroyed while its owner was being
            // read (#164 F12). The pre-frame walk is safe to skip: the frame comes after it. The
            // post-frame walk is not: the window may have been in the frame, at a position its
            // earlier bounds do not cover, so an excluded one fails closed (#164 F13, F14).
            if !unsafe { IsWindow(Some(window)) }.as_bool() {
                if destroyed_window_needs_no_mask(earlier.is_some(), hidden) {
                    continue;
                }
                return None;
            }
            if hidden {
                // The excluded window's own position is unknown: this snapshot cannot be used.
                return None;
            }
            // A non-excluded window without geometry cannot be subtracted as an occluder.
            blind = true;
            continue;
        };
        if bounds.is_empty() {
            continue;
        }
        let occluder = if is_opaque(window) {
            let inset = bounds.inset(corner_inset(unsafe { GetDpiForWindow(window) }));
            (!inset.is_empty()).then_some(inset)
        } else {
            None
        };
        states.push(WindowState {
            handle: window.0 as isize,
            bounds,
            hidden,
            occluder,
        });
    }
    Some(WindowSnapshot { states, blind })
}

/// Whether a window destroyed while its owner was being read can be left out of a snapshot.
///
/// The pre-frame walk runs before the capture, so the frame cannot contain the window. The
/// post-frame walk runs after it: a window that is not excluded does not matter, but an excluded
/// one may be in the frame and its last known bounds do not cover a position it moved to before
/// it died, so it must not be skipped (#164 F12, F13, F14).
fn destroyed_window_needs_no_mask(post_frame: bool, hidden: bool) -> bool {
    !post_frame || !hidden
}

/// Fill the visible pixels of every window owned by an excluded app, from each snapshot.
///
/// A snapshot of `None` (an excluded window's geometry was unreadable), or an excluded window
/// that was in front of the frame but is missing from the snapshot after it, fills the whole
/// frame: its last known bounds do not cover a position it moved to before it vanished. If a
/// non-excluded window had unreadable geometry, occluders are not trusted and every excluded
/// window's full bounds are filled, which keeps the rest of the frame. A window present in both
/// snapshots at different positions may have been captured anywhere between them, so its union
/// (with occluders not subtracted) is filled too, whichever fallback applies (#164 F4, F10, F14).
fn mask_excluded_windows(
    image: &mut RgbImage,
    monitor: Bounds,
    snapshots: [Option<WindowSnapshot>; 2],
) {
    let [before, after] = snapshots;
    let (Some(before), Some(after)) = (before, after) else {
        fill_whole(image);
        return;
    };
    let after_handles: HashSet<isize> = after.states.iter().map(|state| state.handle).collect();
    if before
        .states
        .iter()
        .any(|state| state.hidden && !after_handles.contains(&state.handle))
    {
        // An excluded window that was in front of the frame but is gone from the snapshot after
        // it (closed, hidden, minimized or destroyed) may have moved before it disappeared, so
        // its last known bounds do not cover where the frame caught it (#164 F14).
        fill_whole(image);
        return;
    }
    // A window that moved between the snapshots may have been framed at an intermediate position
    // that is inside neither rectangle. Fill the union without subtracting occluders, since they
    // may have moved too. A window that did not move is handled by the per-snapshot masks below.
    let after_bounds: HashMap<isize, Bounds> = after
        .states
        .iter()
        .filter(|state| state.hidden)
        .map(|state| (state.handle, state.bounds))
        .collect();
    for state in before.states.iter().filter(|state| state.hidden) {
        if let Some(other) = after_bounds.get(&state.handle)
            && *other != state.bounds
        {
            fill_bounds(image, monitor, state.bounds.union(*other));
        }
    }
    if before.blind || after.blind {
        for state in before.states.iter().chain(after.states.iter()) {
            if state.hidden {
                fill_bounds(image, monitor, state.bounds);
            }
        }
        return;
    }
    for states in [before, after] {
        let mut occluders: Vec<Bounds> = Vec::new();
        for state in states.states {
            if state.hidden {
                for part in visible_parts(state.bounds, &occluders) {
                    fill_bounds(image, monitor, part);
                }
            }
            if let Some(occluder) = state.occluder {
                occluders.push(occluder);
            }
        }
    }
}

unsafe extern "system" fn collect_window(window: HWND, param: LPARAM) -> BOOL {
    // SAFETY: `param` is the pointer to the Vec passed to EnumWindows above.
    let windows = unsafe { &mut *(param.0 as *mut Vec<HWND>) };
    windows.push(window);
    TRUE
}

/// A screen rectangle in physical pixels; `right` and `bottom` are exclusive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Bounds {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

impl Bounds {
    fn from_rect(rect: RECT) -> Self {
        Self {
            left: rect.left,
            top: rect.top,
            right: rect.right,
            bottom: rect.bottom,
        }
    }

    fn width(self) -> i32 {
        self.right.saturating_sub(self.left)
    }

    fn height(self) -> i32 {
        self.bottom.saturating_sub(self.top)
    }

    fn is_empty(self) -> bool {
        self.width() <= 0 || self.height() <= 0
    }

    fn clipped(self, outer: Self) -> Self {
        Self {
            left: self.left.max(outer.left),
            top: self.top.max(outer.top),
            right: self.right.min(outer.right),
            bottom: self.bottom.min(outer.bottom),
        }
    }

    fn inset(self, by: i32) -> Self {
        Self {
            left: self.left + by,
            top: self.top + by,
            right: self.right - by,
            bottom: self.bottom - by,
        }
    }

    /// The smallest rectangle containing both, used for a window that moved between snapshots.
    fn union(self, other: Self) -> Self {
        Self {
            left: self.left.min(other.left),
            top: self.top.min(other.top),
            right: self.right.max(other.right),
            bottom: self.bottom.max(other.bottom),
        }
    }

    fn intersection(self, other: Self) -> Option<Self> {
        let hit = self.clipped(other);
        (!hit.is_empty()).then_some(hit)
    }
}

/// The parts of `bounds` not covered by any occluder.
fn visible_parts(bounds: Bounds, occluders: &[Bounds]) -> Vec<Bounds> {
    let mut parts = vec![bounds];
    for occluder in occluders {
        parts = parts
            .into_iter()
            .flat_map(|part| subtract(part, *occluder))
            .collect();
        if parts.is_empty() {
            break;
        }
    }
    parts
}

/// `rect` minus `cut`, as up to four non-overlapping rectangles.
fn subtract(rect: Bounds, cut: Bounds) -> Vec<Bounds> {
    let Some(hit) = rect.intersection(cut) else {
        return vec![rect];
    };
    let mut rest = Vec::with_capacity(4);
    if rect.left < hit.left {
        rest.push(Bounds {
            right: hit.left,
            ..rect
        });
    }
    if hit.right < rect.right {
        rest.push(Bounds {
            left: hit.right,
            ..rect
        });
    }
    if rect.top < hit.top {
        rest.push(Bounds {
            left: hit.left,
            right: hit.right,
            bottom: hit.top,
            ..rect
        });
    }
    if hit.bottom < rect.bottom {
        rest.push(Bounds {
            left: hit.left,
            right: hit.right,
            top: hit.bottom,
            ..rect
        });
    }
    rest
}

/// The window's visible frame in physical pixels, without its DWM shadow when available.
fn window_bounds(window: HWND) -> Option<Bounds> {
    let mut rect = RECT::default();
    let size = size_of::<RECT>() as u32;
    // SAFETY: `rect` is a valid out-pointer of exactly `size` bytes.
    let dwm = unsafe {
        DwmGetWindowAttribute(
            window,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut rect as *mut RECT as *mut _,
            size,
        )
    };
    if dwm.is_err() {
        // SAFETY: `rect` is a valid out-pointer; an old DWM or a destroyed window falls back.
        unsafe { GetWindowRect(window, &mut rect) }.ok()?;
    }
    Some(Bounds::from_rect(rect))
}

fn is_cloaked(window: HWND) -> bool {
    let mut cloaked = 0u32;
    // SAFETY: `cloaked` is a valid out-pointer of the documented size.
    let result = unsafe {
        DwmGetWindowAttribute(
            window,
            DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut _,
            size_of::<u32>() as u32,
        )
    };
    result.is_ok() && cloaked != 0
}

/// A normal opaque window can hide the windows below it. Layered, transparent, composition-
/// surface, region-shaped, backdrop and capture-excluded windows may show what is behind them (or
/// leave a hole to it in the frame), so they are never subtracted as occluders. A failed read is
/// not trusted either.
fn is_opaque(window: HWND) -> bool {
    // SAFETY: a plain style query. GetWindowLongW returns 0 both for an empty style and on
    // failure, so clear the error first and treat a failed read as not opaque.
    unsafe { SetLastError(ERROR_SUCCESS) };
    let style = unsafe { GetWindowLongW(window, GWL_EXSTYLE) };
    if style == 0 && unsafe { GetLastError() } != ERROR_SUCCESS {
        return false;
    }
    let style = style as u32;
    style & (WS_EX_LAYERED.0 | WS_EX_TRANSPARENT.0 | WS_EX_NOREDIRECTIONBITMAP.0) == 0
        && !has_window_region(window)
        && !has_system_backdrop(window)
        && !excluded_from_capture(window)
}

/// Whether Windows.Graphics.Capture leaves the window out of the frame. Such a window is a hole
/// to whatever is behind it, even though its rect is fully opaque, so it cannot be subtracted as
/// an occluder (#164 F11). A failed read counts as excluded for the same reason.
fn excluded_from_capture(window: HWND) -> bool {
    let mut affinity = WDA_NONE.0;
    // SAFETY: `affinity` is a valid out-pointer; the call reads the window's display affinity.
    let read = unsafe { GetWindowDisplayAffinity(window, &mut affinity) };
    read.is_err() || affinity != WDA_NONE.0
}

/// Windows 11 rounds top-level corners; inset an occluder by the corner radius for its DPI.
/// Over-masking the sliver is safe; leaving it unmasked is not.
fn corner_inset(dpi: u32) -> i32 {
    let dpi = if dpi == 0 { 96 } else { dpi };
    (8 * dpi).div_ceil(96) as i32 + 1
}

/// Whether the window is clipped to a region (`SetWindowRgn`), so its rect is not its shape.
fn has_window_region(window: HWND) -> bool {
    let mut rect = RECT::default();
    // SAFETY: `rect` is a valid out-pointer; ERROR (0) means the window has no region.
    (unsafe { GetWindowRgnBox(window, &mut rect) }).0 != 0
}

/// Whether DWM draws a Mica/Acrylic backdrop, which samples what is behind the window.
fn has_system_backdrop(window: HWND) -> bool {
    let mut backdrop = 0i32;
    // SAFETY: `backdrop` is a valid out-pointer of the documented size; older DWM fails, which
    // means there is no backdrop to account for.
    let result = unsafe {
        DwmGetWindowAttribute(
            window,
            DWMWA_SYSTEMBACKDROP_TYPE,
            &mut backdrop as *mut i32 as *mut _,
            size_of::<i32>() as u32,
        )
    };
    // DWMSBT_AUTO (0) and DWMSBT_NONE (1) are opaque; MAINWINDOW/TRANSIENTWINDOW/TABBEDWINDOW
    // (Mica/Acrylic) are not.
    result.is_ok() && backdrop >= 2
}

fn fill_whole(image: &mut RgbImage) {
    for pixel in image.pixels_mut() {
        *pixel = image::Rgb(MASK);
    }
}

/// Fill `bounds` in the captured image with the mask colour. The capture can be scaled relative to
/// the monitor, so screen coordinates are converted through the image size.
fn fill_bounds(image: &mut RgbImage, monitor: Bounds, bounds: Bounds) {
    let (monitor_width, monitor_height) = (monitor.width(), monitor.height());
    let (image_width, image_height) = (image.width(), image.height());
    if monitor_width <= 0 || monitor_height <= 0 || image_width == 0 || image_height == 0 {
        return;
    }
    let pixel = |value: i32, origin: i32, monitor: i32, pixels: u32| {
        let fraction = (f64::from(value) - f64::from(origin)) / f64::from(monitor);
        (fraction * f64::from(pixels))
            .floor()
            .clamp(0.0, f64::from(pixels)) as u32
    };
    let x0 = pixel(bounds.left, monitor.left, monitor_width, image_width);
    let x1 = pixel(bounds.right, monitor.left, monitor_width, image_width);
    let y0 = pixel(bounds.top, monitor.top, monitor_height, image_height);
    let y1 = pixel(bounds.bottom, monitor.top, monitor_height, image_height);
    if x0 >= x1 || y0 >= y1 {
        return;
    }

    let width = image_width as usize;
    let stride = width * 3;
    let raw = image.as_mut();
    for y in y0..y1 {
        let start = y as usize * stride + x0 as usize * 3;
        let end = y as usize * stride + x1 as usize * 3;
        for pixel in raw[start..end].as_chunks_mut::<3>().0 {
            pixel.copy_from_slice(&MASK);
        }
    }
}

fn capture(monitor: HMONITOR, include_cursor: bool) -> Result<(Vec<u8>, u32, u32)> {
    let (device, context) = create_device()?;
    let dxgi: IDXGIDevice = device
        .cast()
        .map_err(|error| wgc("could not get the DXGI device", error))?;
    // SAFETY: `dxgi` is a live DXGI device from the D3D11 device above.
    let inspectable = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi) }
        .map_err(|error| wgc("could not create the WinRT device", error))?;
    let rt_device: IDirect3DDevice = inspectable
        .cast()
        .map_err(|error| wgc("could not get the WinRT D3D11 device", error))?;

    let interop: IGraphicsCaptureItemInterop =
        factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
            .map_err(|error| wgc("could not create the capture interop", error))?;
    // SAFETY: `monitor` is a live HMONITOR from screen::monitor_rect.
    let item: GraphicsCaptureItem = unsafe { interop.CreateForMonitor(monitor) }
        .map_err(|error| wgc("could not capture the monitor", error))?;
    let size = item
        .Size()
        .map_err(|error| wgc("could not read the capture size", error))?;
    if size.Width <= 0 || size.Height <= 0 {
        return Err(os("screenshot", "the monitor has no capture size".into()));
    }

    let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
        &rt_device,
        DirectXPixelFormat::B8G8R8A8UIntNormalized,
        2,
        size,
    )
    .map_err(|error| wgc("could not create the frame pool", error))?;
    let session = pool
        .CreateCaptureSession(&item)
        .map_err(|error| wgc("could not create the capture session", error))?;
    // Both are best effort: the border and cursor APIs are missing on some builds.
    let _ = session.SetIsCursorCaptureEnabled(include_cursor);
    let _ = session.SetIsBorderRequired(false);
    session
        .StartCapture()
        .map_err(|error| wgc("could not start the capture", error))?;

    let frame = wait_for_frame(&pool)?;
    let result = copy_frame(&device, &context, &frame);
    let _ = frame.Close();
    let _ = session.Close();
    let _ = pool.Close();
    result
}

fn wait_for_frame(pool: &Direct3D11CaptureFramePool) -> Result<Direct3D11CaptureFrame> {
    let deadline = Instant::now() + FRAME_TIMEOUT;
    loop {
        match pool.TryGetNextFrame() {
            Ok(frame) => return Ok(frame),
            Err(_) if Instant::now() >= deadline => {
                return Err(os("screenshot", "no frame arrived from the display".into()));
            }
            Err(_) => thread::sleep(FRAME_POLL),
        }
    }
}

fn create_device() -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    for driver in [D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP] {
        let mut device = None;
        let mut context = None;
        // SAFETY: standard D3D11 device creation with valid out-pointers.
        let result = unsafe {
            D3D11CreateDevice(
                None::<&IDXGIAdapter>,
                driver,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&FEATURE_LEVELS),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        };
        if result.is_ok()
            && let (Some(device), Some(context)) = (device, context)
        {
            return Ok((device, context));
        }
    }
    Err(os(
        "screenshot",
        "could not create a Direct3D 11 device".into(),
    ))
}

fn copy_frame(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    frame: &Direct3D11CaptureFrame,
) -> Result<(Vec<u8>, u32, u32)> {
    let surface: IDirect3DSurface = frame
        .Surface()
        .map_err(|error| wgc("could not read the frame surface", error))?;
    let access: IDirect3DDxgiInterfaceAccess = surface
        .cast()
        .map_err(|error| wgc("could not access the frame surface", error))?;
    // SAFETY: the surface is a D3D11 texture owned by the frame pool.
    let texture: ID3D11Texture2D = unsafe { access.GetInterface() }
        .map_err(|error| wgc("could not read the frame texture", error))?;

    let mut desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: `desc` is a valid out-pointer.
    unsafe { texture.GetDesc(&mut desc) };
    if desc.Width == 0 || desc.Height == 0 {
        return Err(os("screenshot", "the captured frame is empty".into()));
    }
    if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM {
        return Err(os(
            "screenshot",
            format!("unexpected captured pixel format {:?}", desc.Format),
        ));
    }

    let staging_desc = D3D11_TEXTURE2D_DESC {
        Width: desc.Width,
        Height: desc.Height,
        MipLevels: 1,
        ArraySize: 1,
        Format: desc.Format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        MiscFlags: 0,
    };
    let mut staging: Option<ID3D11Texture2D> = None;
    // SAFETY: `staging_desc` is valid and `staging` is a valid out-pointer.
    unsafe { device.CreateTexture2D(&staging_desc, None, Some(&mut staging)) }
        .map_err(|error| wgc("could not create the staging texture", error))?;
    let staging =
        staging.ok_or_else(|| os("screenshot", "could not create the staging texture".into()))?;

    // SAFETY: source and destination are valid textures on the same device.
    unsafe { context.CopyResource(&staging, &texture) };

    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    // SAFETY: the staging texture has CPU read access and is not used elsewhere.
    unsafe { context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped as *mut _)) }
        .map_err(|error| wgc("could not map the captured frame", error))?;

    let width = desc.Width as usize;
    let height = desc.Height as usize;
    let pitch = mapped.RowPitch as usize;
    let mut rgb = vec![0u8; width * height * 3];
    if mapped.pData.is_null() || pitch < width * 4 {
        // SAFETY: the subresource was mapped above.
        unsafe { context.Unmap(&staging, 0) };
        return Err(os("screenshot", "the captured frame has no pixels".into()));
    }
    for y in 0..height {
        // SAFETY: the mapped buffer holds `pitch` bytes per row for `height` rows.
        let row = unsafe {
            std::slice::from_raw_parts((mapped.pData as *const u8).add(y * pitch), width * 4)
        };
        let out = &mut rgb[y * width * 3..(y + 1) * width * 3];
        bgra_row_to_rgb(row, out);
    }
    // SAFETY: unmaps the subresource mapped above.
    unsafe { context.Unmap(&staging, 0) };

    Ok((rgb, desc.Width, desc.Height))
}

/// Convert one tightly packed BGRA row to RGB, dropping alpha.
fn bgra_row_to_rgb(row: &[u8], rgb: &mut [u8]) {
    for (pixel, out) in row
        .as_chunks::<4>()
        .0
        .iter()
        .zip(rgb.as_chunks_mut::<3>().0.iter_mut())
    {
        out[0] = pixel[2];
        out[1] = pixel[1];
        out[2] = pixel[0];
    }
}

/// Scale `(width, height)` so the long edge is at most `max`, never upscaling.
fn fit(width: u32, height: u32, max: u32) -> (u32, u32) {
    let long = width.max(height);
    if long == 0 || max == 0 {
        return (width.max(1), height.max(1));
    }
    let scale = (f64::from(max) / f64::from(long)).min(1.0);
    (
        ((f64::from(width) * scale).round() as u32).max(1),
        ((f64::from(height) * scale).round() as u32).max(1),
    )
}

fn encode_jpeg(image: &RgbImage) -> Result<Vec<u8>> {
    let mut jpeg = Vec::new();
    JpegEncoder::new_with_quality(&mut jpeg, JPEG_QUALITY)
        .encode(
            image.as_raw(),
            image.width(),
            image.height(),
            ExtendedColorType::Rgb8,
        )
        .map_err(|error| os("screenshot", format!("JPEG encoding failed: {error}")))?;
    Ok(jpeg)
}

/// Map a capture failure, treating an access block as a permission, not an OS error.
fn wgc(step: &str, error: windows::core::Error) -> DriverError {
    if error.code() == E_ACCESSDENIED {
        DriverError::PermissionDenied(Permission::ScreenCapture)
    } else {
        os("screenshot", format!("{step}: {error}"))
    }
}

fn os(operation: &'static str, message: String) -> DriverError {
    DriverError::Os { operation, message }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scales_the_long_edge_down_only() {
        assert_eq!(fit(2940, 1912, 1568), (1568, 1020));
        assert_eq!(fit(1000, 3000, 1568), (523, 1568));
        assert_eq!(fit(800, 600, 1568), (800, 600));
    }

    #[test]
    fn the_occluder_inset_covers_rounded_corners_at_every_dpi() {
        assert_eq!(corner_inset(0), corner_inset(96));
        assert_eq!(corner_inset(96), 9);
        assert_eq!(corner_inset(192), 17);
    }

    #[test]
    fn converts_a_padded_bgra_row_to_rgb() {
        // Two pixels, followed by two bytes of row padding.
        let row = [0x10, 0x20, 0x30, 0xFF, 0x40, 0x50, 0x60, 0xFF, 0xAA, 0xBB];
        let mut rgb = [0u8; 6];
        bgra_row_to_rgb(&row[..8], &mut rgb);
        assert_eq!(rgb, [0x30, 0x20, 0x10, 0x60, 0x50, 0x40]);
    }

    fn bounds(left: i32, top: i32, right: i32, bottom: i32) -> Bounds {
        Bounds {
            left,
            top,
            right,
            bottom,
        }
    }

    fn area(parts: &[Bounds]) -> i32 {
        parts.iter().map(|part| part.width() * part.height()).sum()
    }

    #[test]
    fn visible_parts_keep_only_what_higher_windows_leave() {
        let excluded = bounds(0, 0, 100, 100);
        let parts = visible_parts(excluded, &[bounds(25, 25, 75, 75)]);
        assert_eq!(area(&parts), 10_000 - 2_500);
        assert!(
            parts
                .iter()
                .all(|part| part.intersection(bounds(25, 25, 75, 75)).is_none())
        );
    }

    #[test]
    fn a_fully_covered_window_has_no_visible_parts() {
        let excluded = bounds(10, 10, 20, 20);
        assert!(visible_parts(excluded, &[bounds(0, 0, 100, 100)]).is_empty());
    }

    #[test]
    fn several_occluders_can_leave_a_small_visible_region() {
        let excluded = bounds(0, 0, 100, 100);
        let parts = visible_parts(
            excluded,
            &[bounds(-10, -10, 50, 50), bounds(50, 50, 110, 110)],
        );
        assert_eq!(area(&parts), 10_000 - 2_500 - 2_500);
    }

    #[test]
    fn a_window_is_clipped_to_the_captured_monitor() {
        let excluded = bounds(900, 0, 1_100, 100);
        let clipped = excluded.clipped(bounds(0, 0, 1_000, 1_080));
        assert_eq!(clipped, bounds(900, 0, 1_000, 100));
    }

    fn state(handle: isize, bounds: Bounds, hidden: bool) -> WindowState {
        WindowState {
            handle,
            bounds,
            hidden,
            occluder: None,
        }
    }

    fn snapshot(states: Vec<WindowState>) -> WindowSnapshot {
        WindowSnapshot {
            states,
            blind: false,
        }
    }

    fn picture() -> RgbImage {
        RgbImage::from_pixel(100, 100, image::Rgb([100, 100, 100]))
    }

    const MONITOR: Bounds = Bounds {
        left: 0,
        top: 0,
        right: 100,
        bottom: 100,
    };

    #[test]
    fn an_excluded_window_that_moved_is_masked_across_both_positions() {
        // The frame may have caught the window between the two samples, inside neither
        // rectangle: the union is filled, occluders not subtracted (#164 F4).
        let before = snapshot(vec![state(7, bounds(0, 0, 10, 10), true)]);
        let after = snapshot(vec![state(7, bounds(50, 50, 60, 60), true)]);
        let mut image = picture();
        mask_excluded_windows(&mut image, MONITOR, [Some(before), Some(after)]);
        assert_eq!(image.get_pixel(5, 5).0, MASK);
        assert_eq!(image.get_pixel(55, 55).0, MASK);
        assert_eq!(
            image.get_pixel(30, 30).0,
            MASK,
            "the intermediate position is covered"
        );
        assert_eq!(image.get_pixel(90, 90).0, [100, 100, 100]);
    }

    #[test]
    fn a_still_window_still_respects_the_windows_above_it() {
        let snap = || {
            snapshot(vec![
                WindowState {
                    handle: 1,
                    bounds: bounds(0, 0, 100, 100),
                    hidden: false,
                    occluder: Some(bounds(0, 0, 100, 100)),
                },
                state(2, bounds(10, 10, 20, 20), true),
            ])
        };
        let mut image = picture();
        mask_excluded_windows(&mut image, MONITOR, [Some(snap()), Some(snap())]);
        assert_eq!(
            image.get_pixel(15, 15).0,
            [100, 100, 100],
            "a window that did not move keeps its occluders"
        );
    }

    #[test]
    fn an_unreadable_non_excluded_window_keeps_the_rest_of_the_frame() {
        // Nothing above an excluded window can be trusted, so its full bounds are filled, but the
        // frame is not blanked (#164 F6).
        let blind = || WindowSnapshot {
            states: vec![state(2, bounds(10, 10, 20, 20), true)],
            blind: true,
        };
        let mut image = picture();
        mask_excluded_windows(&mut image, MONITOR, [Some(blind()), Some(blind())]);
        assert_eq!(image.get_pixel(15, 15).0, MASK);
        assert_eq!(image.get_pixel(90, 90).0, [100, 100, 100]);
    }

    #[test]
    fn a_window_destroyed_during_the_post_frame_walk_is_skipped_only_when_it_cannot_matter() {
        // Before the frame, a destroyed window cannot be in it.
        assert!(destroyed_window_needs_no_mask(false, true));
        // After it, a non-excluded window does not matter, but an excluded one may be in the
        // frame at a position its earlier bounds do not cover.
        assert!(destroyed_window_needs_no_mask(true, false));
        assert!(!destroyed_window_needs_no_mask(true, true));
    }

    #[test]
    fn a_hidden_window_that_vanishes_before_the_second_snapshot_blanks_the_frame() {
        // It may have moved before it closed or was hidden, so its last bounds are not enough.
        let before = snapshot(vec![state(7, bounds(10, 10, 20, 20), true)]);
        let after = snapshot(vec![]);
        let mut image = picture();
        mask_excluded_windows(&mut image, MONITOR, [Some(before), Some(after)]);
        assert!(image.pixels().all(|pixel| pixel.0 == MASK));
    }

    #[test]
    fn a_moved_window_is_masked_across_both_positions_when_occluders_are_distrusted() {
        // The unreadable window makes every occluder untrusted, but it says nothing about where
        // the moved window was in between (#164 F10).
        let blind = |states| WindowSnapshot {
            states,
            blind: true,
        };
        let before = blind(vec![
            state(1, bounds(0, 0, 1, 1), false),
            state(7, bounds(0, 0, 10, 10), true),
        ]);
        let after = blind(vec![state(7, bounds(50, 50, 60, 60), true)]);
        let mut image = picture();
        mask_excluded_windows(&mut image, MONITOR, [Some(before), Some(after)]);
        assert_eq!(image.get_pixel(5, 5).0, MASK);
        assert_eq!(image.get_pixel(55, 55).0, MASK);
        assert_eq!(
            image.get_pixel(30, 30).0,
            MASK,
            "the intermediate position is covered"
        );
        assert_eq!(image.get_pixel(90, 90).0, [100, 100, 100]);
    }

    #[test]
    fn an_excluded_windows_unknown_geometry_blanks_the_frame() {
        let snapshot = snapshot(vec![]);
        let mut image = picture();
        mask_excluded_windows(&mut image, MONITOR, [Some(snapshot), None]);
        assert!(image.pixels().all(|pixel| pixel.0 == MASK));
    }

    #[test]
    fn filling_a_bounds_touches_only_that_region() {
        let mut image = RgbImage::from_pixel(10, 10, image::Rgb([100, 100, 100]));
        fill_bounds(&mut image, bounds(0, 0, 10, 10), bounds(2, 3, 5, 6));
        assert_eq!(image.get_pixel(2, 3).0, MASK);
        assert_eq!(image.get_pixel(4, 5).0, MASK);
        assert_eq!(image.get_pixel(5, 5).0, [100, 100, 100]);
        assert_eq!(image.get_pixel(2, 6).0, [100, 100, 100]);
        assert_eq!(image.get_pixel(0, 0).0, [100, 100, 100]);
    }

    #[test]
    fn filling_scales_from_the_monitor_to_the_captured_image() {
        let mut image = RgbImage::from_pixel(20, 20, image::Rgb([100, 100, 100]));
        fill_bounds(&mut image, bounds(0, 0, 10, 10), bounds(2, 2, 4, 4));
        assert_eq!(image.get_pixel(4, 4).0, MASK);
        assert_eq!(image.get_pixel(7, 7).0, MASK);
        assert_eq!(image.get_pixel(3, 4).0, [100, 100, 100]);
        assert_eq!(image.get_pixel(8, 4).0, [100, 100, 100]);
    }

    #[test]
    fn encodes_a_jpeg_with_the_expected_markers() {
        let image = RgbImage::from_raw(2, 2, vec![0x80; 2 * 2 * 3]).expect("image");
        let jpeg = encode_jpeg(&image).expect("jpeg");
        assert!(jpeg.starts_with(&[0xFF, 0xD8]));
        assert!(jpeg.ends_with(&[0xFF, 0xD9]));
    }

    #[test]
    fn a_crop_is_centered_on_the_point() {
        assert_eq!(
            crop_rect(1920, 1080, (0.5, 0.5), (800, 600)),
            (560, 240, 800, 600)
        );
    }

    #[test]
    fn a_crop_near_an_edge_moves_inside_without_shrinking() {
        assert_eq!(
            crop_rect(1920, 1080, (0.0, 0.0), (800, 600)),
            (0, 0, 800, 600)
        );
        assert_eq!(
            crop_rect(1920, 1080, (1.0, 1.0), (800, 600)),
            (1120, 480, 800, 600)
        );
    }

    #[test]
    fn a_crop_larger_than_the_display_is_the_display() {
        assert_eq!(
            crop_rect(640, 480, (0.5, 0.5), (800, 600)),
            (0, 0, 640, 480)
        );
    }

    #[test]
    fn a_crop_ignores_a_point_outside_the_display() {
        assert_eq!(
            crop_rect(1920, 1080, (-1.0, 2.0), (800, 600)),
            (0, 480, 800, 600)
        );
    }

    #[test]
    fn a_crop_image_reports_the_region_it_covers() {
        let image = RgbImage::from_raw(200, 100, vec![0x80; 200 * 100 * 3]).expect("image");
        let crop = crop_image(
            &image,
            CursorCropRequest {
                at: (0.5, 0.5),
                size: (100, 50),
            },
        )
        .expect("crop");
        assert_eq!(crop.region, (0.25, 0.25, 0.5, 0.5));
        assert!(crop.jpeg.starts_with(&[0xFF, 0xD8]));
        assert!(crop.jpeg.ends_with(&[0xFF, 0xD9]));
    }

    #[test]
    fn a_crop_that_cannot_be_taken_leaves_no_crop_rather_than_failing() {
        let image = RgbImage::new(0, 0);
        let request = CursorCropRequest {
            at: (0.5, 0.5),
            size: (100, 50),
        };
        assert!(optional_crop(&image, Some(request)).is_none());

        let image = RgbImage::new(200, 100);
        assert!(optional_crop(&image, Some(request)).is_some());
        assert!(optional_crop(&image, None).is_none());
    }

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT {
            left,
            top,
            right,
            bottom,
        }
    }

    #[test]
    fn a_window_without_area_needs_no_exclusion() {
        assert!(!has_capture_area(&rect(0, 0, 0, 0)));
        assert!(!has_capture_area(&rect(10, 10, 10, 40)));
        assert!(!has_capture_area(&rect(10, 10, 40, 10)));
        assert!(has_capture_area(&rect(-20, 0, 100, 50)));
    }

    #[test]
    fn the_exclusion_callback_skips_a_zero_area_or_destroyed_own_window() {
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, WINDOW_EX_STYLE, WS_POPUP, WS_VISIBLE,
        };
        use windows::core::w;
        let mut excluded = true;
        let param = LPARAM(&mut excluded as *mut bool as isize);
        // SAFETY: a 0×0 popup of the system `STATIC` class, destroyed before the test returns.
        unsafe {
            let window = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!(""),
                WS_POPUP | WS_VISIBLE,
                0,
                0,
                0,
                0,
                None,
                None,
                None,
                None,
            )
            .expect("own helper window");
            assert!(exclude_window(window, param).as_bool());
            assert!(IsWindowVisible(window).as_bool());
            let _ = DestroyWindow(window);
            assert!(exclude_window(window, param).as_bool());
        }
        assert!(excluded);
    }

    #[test]
    fn an_empty_allowlist_returns_no_image() {
        assert!(screenshot(&ScreenshotRequest::default(), &CapturePolicy::default()).is_err());
    }

    #[test]
    #[ignore = "captures the screen; needs an interactive desktop session"]
    fn screenshot_live() {
        let app = process::focused_app().expect("frontmost app");
        let policy = CapturePolicy::default();
        policy.set(vec![app.id.expect("stable app id")]);
        let shot = screenshot(&ScreenshotRequest::default(), &policy).expect("screenshot");
        println!("{shot:?}");
        assert!(shot.jpeg.starts_with(&[0xFF, 0xD8]));
        assert!(shot.jpeg.ends_with(&[0xFF, 0xD9]));
        assert!(shot.width <= 1568 && shot.height <= 1568);
        assert_ne!(shot.display.0, 0);
    }
}
