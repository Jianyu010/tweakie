//! Cursor position and screenshots. Port of the cursor math and `Screenshot` in
//! `Sources/TweakieCore/Context/ContextCapture.swift`.
//!
//! Everything here uses CoreGraphics and ScreenCaptureKit, not NSScreen/NSEvent, so it runs on
//! any thread. ScreenCaptureKit answers on its own queue; we block on a channel for the reply.

use std::collections::HashMap;
use std::ptr::NonNull;
use std::sync::mpsc;
use std::time::Duration;

use block2::RcBlock;
use driver::{
    CapturePolicy, CursorPosition, DisplayId, DriverError, FocusedApp, Permission, Rect, Result,
    Screenshot, ScreenshotRequest, VisibleWindow, WindowId,
};
use objc2::AnyThread;
use objc2::rc::{Retained, autoreleasepool};
use objc2_core_foundation::{
    CFArray, CFDictionary, CFMutableData, CFNumber, CFRetained, CFString, CFType,
};
use objc2_core_graphics::{
    CGDirectDisplayID, CGDisplayBounds, CGDisplayCopyDisplayMode, CGDisplayMode, CGError, CGEvent,
    CGGetActiveDisplayList, CGGetDisplaysWithPoint, CGImage, CGMainDisplayID,
    CGPreflightScreenCaptureAccess, CGWindowListCopyWindowInfo, CGWindowListOption,
    kCGNullWindowID, kCGWindowAlpha, kCGWindowBounds, kCGWindowLayer, kCGWindowName,
    kCGWindowNumber, kCGWindowOwnerPID,
};
use objc2_foundation::{NSArray, NSError};
use objc2_image_io::{CGImageDestination, kCGImageDestinationLossyCompressionQuality};
use objc2_screen_capture_kit::{
    SCContentFilter, SCDisplay, SCScreenshotManager, SCShareableContent, SCStreamConfiguration,
    SCWindow,
};

const JPEG_QUALITY: f64 = 0.8;
const REPLY_TIMEOUT: Duration = Duration::from_secs(10);
/// SCStreamErrorUserDeclined.
const USER_DECLINED: isize = -3801;

pub fn screen_capture_granted() -> bool {
    CGPreflightScreenCaptureAccess()
}

pub fn cursor() -> Result<CursorPosition> {
    // Global coordinates in points, origin top-left of the main display.
    let event = CGEvent::new(None).ok_or_else(|| os("cursor", "could not read the cursor"))?;
    let point = CGEvent::location(Some(&event));
    let (display, x, y) = normalize(point.x, point.y);
    Ok(CursorPosition { display, x, y })
}

/// A global point in points as the display it is on and fractions (0..=1) of that display.
pub fn normalize(x: f64, y: f64) -> (DisplayId, f64, f64) {
    let display = display_at(x, y);
    let bounds = CGDisplayBounds(display);
    let fraction = |v: f64, origin: f64, len: f64| {
        if len > 0.0 {
            ((v - origin) / len).clamp(0.0, 1.0)
        } else {
            0.0
        }
    };
    (
        DisplayId(display.into()),
        fraction(x, bounds.origin.x, bounds.size.width),
        fraction(y, bounds.origin.y, bounds.size.height),
    )
}

/// Normalizes a global rect in points `(x, y, width, height)` against its display's bounds.
pub fn normalize_rect(x: f64, y: f64, width: f64, height: f64) -> (DisplayId, Rect) {
    let cx = x + width * 0.5;
    let cy = y + height * 0.5;
    let display = display_at(cx, cy);
    let bounds = CGDisplayBounds(display);
    let rect = normalize_rect_against_bounds(
        (x, y, width, height),
        (
            bounds.origin.x,
            bounds.origin.y,
            bounds.size.width,
            bounds.size.height,
        ),
    );
    (DisplayId(display.into()), rect)
}

/// Pure arithmetic to normalize a global rect against display bounds, clamped to `0.0..=1.0`.
pub fn normalize_rect_against_bounds(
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

/// The window number of `pid`'s frontmost on-screen window (#418). The capture keeps it so a
/// later accessibility read can revisit the same window after Tweakie's panel becomes frontmost.
pub fn front_window(pid: u32) -> Option<u64> {
    let pid = i32::try_from(pid).ok()?;
    on_screen_window(pid, None)
}

/// Whether `window` is still an open window of `pid` (#418). Read-only. A minimized window or
/// one on another Space is open too, so the full window list is checked, not the on-screen one;
/// the caller separately checks whether it is still the app's front window.
pub fn window_exists(window: WindowId, pid: u32) -> bool {
    let Ok(pid) = i32::try_from(pid) else {
        return false;
    };
    scan_windows(
        CGWindowListOption::OptionAll | CGWindowListOption::ExcludeDesktopElements,
        pid,
        Some(window.0),
        false,
    )
    .is_some()
}

/// Scan CGWindowList's front-to-back order for a layer-0 visible window of `pid`, optionally a
/// specific window number. Window numbers and owner pids do not need the screen-recording
/// permission.
fn on_screen_window(pid: i32, wanted: Option<u64>) -> Option<u64> {
    scan_windows(
        CGWindowListOption::OptionOnScreenOnly | CGWindowListOption::ExcludeDesktopElements,
        pid,
        wanted,
        true,
    )
}

/// The first window of `pid` in `options` order, optionally a specific number. With `front`,
/// only visible layer-0 windows count, which is what names an app's front window; without it,
/// the full list is accepted, so a minimized or other-Space window still exists.
fn scan_windows(
    options: CGWindowListOption,
    pid: i32,
    wanted: Option<u64>,
    front: bool,
) -> Option<u64> {
    autoreleasepool(|_| {
        let raw = CGWindowListCopyWindowInfo(options, kCGNullWindowID)?;
        // SAFETY: CGWindowListCopyWindowInfo returns a CFArray of
        // CFDictionary<CFString, CFType>.
        let list: &CFArray<CFDictionary<CFString, CFType>> = unsafe { raw.cast_unchecked() };
        for dict in list.iter() {
            // SAFETY: reading immutable CoreGraphics dictionary keys.
            if front && dict_i64(&dict, unsafe { kCGWindowLayer }).unwrap_or(-1) != 0 {
                continue;
            }
            if front {
                let alpha = dict_f64(&dict, unsafe { kCGWindowAlpha }).unwrap_or(1.0);
                if alpha <= 0.05 {
                    continue;
                }
            }
            if dict_i64(&dict, unsafe { kCGWindowOwnerPID }) != Some(pid as i64) {
                continue;
            }
            let Some(number) = dict_i64(&dict, unsafe { kCGWindowNumber })
                .and_then(|number| u64::try_from(number).ok())
            else {
                continue;
            };
            match wanted {
                Some(wanted) if wanted != number => {}
                _ => return Some(number),
            }
        }
        None
    })
}

/// The frontmost layer-0 window that is not Tweakie's own, as its owner pid and window name:
/// the app the user was in before focus returned to Tweakie's panel (#605). Read-only and
/// needs no Screen Recording permission.
pub fn app_behind_own() -> Option<(i32, Option<String>)> {
    autoreleasepool(|_| {
        let options =
            CGWindowListOption::OptionOnScreenOnly | CGWindowListOption::ExcludeDesktopElements;
        let raw_list = CGWindowListCopyWindowInfo(options, kCGNullWindowID)?;
        // SAFETY: CGWindowListCopyWindowInfo returns a CFArray of CFDictionary<CFString, CFType>.
        let list: &CFArray<CFDictionary<CFString, CFType>> = unsafe { raw_list.cast_unchecked() };
        let own_pid = std::process::id() as i32;
        for dict in list.iter() {
            // SAFETY: reading immutable CoreGraphics dictionary keys.
            let layer = dict_i64(&dict, unsafe { kCGWindowLayer }).unwrap_or(-1);
            if layer != 0 {
                continue;
            }
            let alpha = dict_f64(&dict, unsafe { kCGWindowAlpha }).unwrap_or(1.0);
            if alpha <= 0.05 {
                continue;
            }
            let Some(pid) =
                dict_i64(&dict, unsafe { kCGWindowOwnerPID }).and_then(|p| i32::try_from(p).ok())
            else {
                continue;
            };
            if pid == own_pid {
                continue;
            }
            let Some((_, _, width, height)) = dict_bounds(&dict) else {
                continue;
            };
            if width < 160.0 || height < 120.0 {
                continue;
            }
            let title =
                dict_string(&dict, unsafe { kCGWindowName }).filter(|t| !t.trim().is_empty());
            return Some((pid, title));
        }
        None
    })
}

/// Lists visible layer-0 regular application windows in front-to-back Z-order via CoreGraphics
/// `CGWindowListCopyWindowInfo`. Requires no Screen Recording permission, excludes desktop
/// wallpaper/system overlays and Tweakie's own windows, and redacts `app`/`title` to `None`
/// for apps not allowed by [`CapturePolicy`] while preserving a stable numeric `window_id` for
/// local, model-free geometry docking.
pub fn visible_windows(
    policy: &CapturePolicy,
    frontmost_pid: Option<i32>,
    regular_apps: &HashMap<i32, String>,
) -> Result<Vec<VisibleWindow>> {
    autoreleasepool(|_| {
        let options =
            CGWindowListOption::OptionOnScreenOnly | CGWindowListOption::ExcludeDesktopElements;
        let Some(raw_list) = CGWindowListCopyWindowInfo(options, kCGNullWindowID) else {
            return Err(os(
                "visible_windows",
                "CGWindowListCopyWindowInfo returned null",
            ));
        };
        // SAFETY: CGWindowListCopyWindowInfo returns a CFArray of CFDictionary<CFString, CFType>.
        let list: &CFArray<CFDictionary<CFString, CFType>> = unsafe { raw_list.cast_unchecked() };
        let own_pid = std::process::id() as i32;
        let mut frontmost_marked = false;
        let mut out = Vec::new();

        for dict in list.iter() {
            // SAFETY: reading immutable CoreGraphics dictionary keys.
            let layer = dict_i64(&dict, unsafe { kCGWindowLayer }).unwrap_or(-1);
            if layer != 0 {
                continue;
            }
            let alpha = dict_f64(&dict, unsafe { kCGWindowAlpha }).unwrap_or(1.0);
            if alpha <= 0.05 {
                continue;
            }
            let Some(pid) =
                dict_i64(&dict, unsafe { kCGWindowOwnerPID }).and_then(|p| i32::try_from(p).ok())
            else {
                continue;
            };
            if pid == own_pid {
                continue;
            }
            // Only include windows owned by Regular foreground applications (or the frontmost app)
            // so background agents, input methods, Dock, ControlCenter, and system overlays
            // never pollute the geometry working set.
            let Some(bundle_id) = regular_apps.get(&pid) else {
                continue;
            };
            let Some((x, y, width, height)) = dict_bounds(&dict) else {
                continue;
            };
            // Ignore tiny utility popovers, tooltips, or 1x1 helper windows.
            if width < 160.0 || height < 120.0 {
                continue;
            }
            let window_id = dict_i64(&dict, unsafe { kCGWindowNumber })
                .and_then(|n| u64::try_from(n).ok())
                .unwrap_or(pid as u64);
            let (display, rect) = normalize_rect(x, y, width, height);
            if rect.width <= 0.0 || rect.height <= 0.0 {
                continue;
            }
            // Exclude Finder's full-screen desktop background window if it ever appears at layer 0
            // while Finder is not the focused app.
            if bundle_id == "com.apple.finder"
                && Some(pid) != frontmost_pid
                && rect.width >= 0.98
                && rect.height >= 0.95
            {
                continue;
            }

            let app_check = FocusedApp {
                id: (!bundle_id.trim().is_empty()).then(|| bundle_id.clone()),
                pid: u32::try_from(pid).ok(),
                ..Default::default()
            };
            let allowed = !policy.is_excluded(&app_check);
            let focused = if Some(pid) == frontmost_pid && !frontmost_marked {
                frontmost_marked = true;
                true
            } else {
                false
            };
            let title = if allowed {
                // SAFETY: reading immutable CoreGraphics dictionary key.
                dict_string(&dict, unsafe { kCGWindowName }).filter(|t| !t.trim().is_empty())
            } else {
                None
            };
            out.push(VisibleWindow {
                window_id,
                app: allowed
                    .then(|| bundle_id.clone())
                    .filter(|s| !s.trim().is_empty()),
                title,
                display,
                rect,
                focused,
            });
        }
        Ok(out)
    })
}

fn dict_i64(dict: &CFDictionary<CFString, CFType>, key: &CFString) -> Option<i64> {
    dict.get(key)?.downcast_ref::<CFNumber>()?.as_i64()
}

fn dict_f64(dict: &CFDictionary<CFString, CFType>, key: &CFString) -> Option<f64> {
    dict.get(key)?.downcast_ref::<CFNumber>()?.as_f64()
}

fn dict_string(dict: &CFDictionary<CFString, CFType>, key: &CFString) -> Option<String> {
    dict.get(key)?
        .downcast_ref::<CFString>()
        .map(|s| s.to_string())
}

fn dict_bounds(dict: &CFDictionary<CFString, CFType>) -> Option<(f64, f64, f64, f64)> {
    // SAFETY: kCGWindowBounds is a CFDictionary mapping "X", "Y", "Width", "Height" to CFNumbers.
    let raw = dict.get(unsafe { kCGWindowBounds })?;
    let bounds: &CFDictionary = raw.downcast_ref::<CFDictionary>()?;
    let bounds: &CFDictionary<CFString, CFType> = unsafe { bounds.cast_unchecked() };
    let x = dict_f64(bounds, &CFString::from_static_str("X"))?;
    let y = dict_f64(bounds, &CFString::from_static_str("Y"))?;
    let w = dict_f64(bounds, &CFString::from_static_str("Width"))?;
    let h = dict_f64(bounds, &CFString::from_static_str("Height"))?;
    Some((x, y, w, h))
}

/// Every active display. The Recorder captures the one under the cursor at 2 fps and the others
/// at one frame every 2 s (ADR-0003).
pub fn displays() -> Result<Vec<DisplayId>> {
    let mut count = 0u32;
    // SAFETY: a null list just asks for the count.
    let first = unsafe { CGGetActiveDisplayList(0, std::ptr::null_mut(), &mut count) };
    if first != CGError::Success {
        return Err(os("displays", "could not count the displays"));
    }
    if count == 0 {
        return Err(os("displays", "no active display"));
    }
    let mut ids: Vec<CGDirectDisplayID> = vec![0; count as usize];
    // SAFETY: the vector has room for `count` ids, and the API writes at most that many.
    let err = unsafe { CGGetActiveDisplayList(count, ids.as_mut_ptr(), &mut count) };
    if err != CGError::Success {
        return Err(os("displays", "could not list the displays"));
    }
    ids.truncate(count as usize);
    Ok(ids.into_iter().map(|id| DisplayId(u64::from(id))).collect())
}

/// Returns the global logical bounds of `display` in points (origin top-left of primary display).
pub fn display_bounds(display: DisplayId) -> Result<Rect> {
    let id = CGDirectDisplayID::try_from(display.0)
        .map_err(|_| os("display_bounds", "unknown display"))?;
    let bounds = CGDisplayBounds(id);
    Ok(Rect {
        x: bounds.origin.x,
        y: bounds.origin.y,
        width: bounds.size.width,
        height: bounds.size.height,
    })
}

fn display_at(x: f64, y: f64) -> CGDirectDisplayID {
    let mut display: CGDirectDisplayID = 0;
    let mut count = 0u32;
    let point = objc2_core_foundation::CGPoint { x, y };
    // SAFETY: both out-pointers are valid for one element.
    let err = unsafe { CGGetDisplaysWithPoint(point, 1, &mut display, &mut count) };
    if err == CGError::Success && count > 0 {
        display
    } else {
        CGMainDisplayID()
    }
}

pub fn screenshot(request: &ScreenshotRequest, policy: &CapturePolicy) -> Result<Screenshot> {
    if !screen_capture_granted() {
        return Err(DriverError::PermissionDenied(Permission::ScreenCapture));
    }
    if !policy.allows_any() {
        return Err(os("screenshot", "no apps are allowed"));
    }
    let display_id = match request.display {
        Some(DisplayId(id)) => {
            CGDirectDisplayID::try_from(id).map_err(|_| os("screenshot", "unknown display"))?
        }
        None => cursor().map_or_else(|_| CGMainDisplayID(), |c| c.display.0 as u32),
    };
    autoreleasepool(|_| capture(display_id, request, policy))
}

/// Retained Objective-C or CF objects handed from ScreenCaptureKit's queue to the caller.
struct Reply<T>(T);
// SAFETY: the objects are immutable results, only touched by the receiving thread afterwards.
unsafe impl<T> Send for Reply<T> {}

fn capture(
    display_id: CGDirectDisplayID,
    request: &ScreenshotRequest,
    policy: &CapturePolicy,
) -> Result<Screenshot> {
    let content = shareable_content()?;
    // SAFETY: plain property reads on a valid SCShareableContent.
    let displays = unsafe { content.displays() };
    let display: Retained<SCDisplay> = displays
        .iter()
        // SAFETY: as above.
        .find(|d| unsafe { d.displayID() } == display_id)
        .or_else(|| displays.firstObject())
        .ok_or_else(|| os("screenshot", "no display found"))?;

    // Include only positively identified, explicitly allowed windows. An app that launches or
    // opens a window after this snapshot is absent from the filter, so default-deny does not
    // depend on finding every new window to exclude. Tweakie is never included.
    let own_pid = std::process::id() as i32;
    // SAFETY: as above.
    let mut visible: Vec<Retained<SCWindow>> = Vec::new();
    for window in unsafe { content.windows() }.iter() {
        // SAFETY: as above.
        let Some(owner) = (unsafe { window.owningApplication() }) else {
            continue;
        };
        // SAFETY: as above.
        let pid = unsafe { owner.processID() };
        if pid == own_pid {
            continue;
        }
        // SAFETY: the owner is a valid SCRunningApplication.
        let app = FocusedApp {
            id: Some(unsafe { owner.bundleIdentifier() }.to_string()),
            pid: u32::try_from(pid).ok(),
            ..Default::default()
        };
        if !policy.is_excluded(&app) {
            visible.push(window);
        }
    }
    if visible.is_empty() {
        return Err(os("screenshot", "no allowed windows on this display"));
    }
    let included_windows = NSArray::from_retained_slice(&visible);
    // SAFETY: valid display and window array.
    let filter = unsafe {
        SCContentFilter::initWithDisplay_includingWindows(
            SCContentFilter::alloc(),
            &display,
            &included_windows,
        )
    };

    // Size in pixels: the display mode's backing size, scaled down to the long-edge limit.
    let mode = CGDisplayCopyDisplayMode(display_id);
    // SAFETY: as above.
    let (points_w, points_h) = unsafe { (display.width() as f64, display.height() as f64) };
    let pixel_w = match CGDisplayMode::pixel_width(mode.as_deref()) {
        0 => points_w,
        w => w as f64,
    };
    let pixel_h = match CGDisplayMode::pixel_height(mode.as_deref()) {
        0 => points_h,
        h => h as f64,
    };
    let (width, height) = fit(pixel_w, pixel_h, request.max_dimension);

    // SAFETY: setters on a fresh configuration.
    let config = unsafe { SCStreamConfiguration::new() };
    unsafe {
        config.setWidth(width);
        config.setHeight(height);
        config.setShowsCursor(request.include_cursor);
    }

    let image = capture_image(&filter, &config)?;
    let jpeg = encode_jpeg(&image)?;
    Ok(Screenshot {
        jpeg,
        width: CGImage::width(Some(&image)) as u32,
        height: CGImage::height(Some(&image)) as u32,
        display: DisplayId(display_id.into()),
        // Not implemented on macOS yet (#141): attention frames carry no cursor crop here.
        cursor_crop: None,
    })
}

/// Scale `(w, h)` so the long edge is at most `max` pixels, never up.
pub fn fit(w: f64, h: f64, max: u32) -> (usize, usize) {
    let long = w.max(h);
    let scale = if long > 0.0 {
        (f64::from(max) / long).min(1.0)
    } else {
        1.0
    };
    ((w * scale).round() as usize, (h * scale).round() as usize)
}

fn shareable_content() -> Result<Retained<SCShareableContent>> {
    // ScreenCaptureKit needs the CoreGraphics connection set up; this does it in CLI processes.
    let _ = CGMainDisplayID();
    let (tx, rx) = mpsc::channel();
    let block = RcBlock::new(
        move |content: *mut SCShareableContent, error: *mut NSError| {
            // SAFETY: the pointers are valid for the duration of the callback; we retain them.
            let reply = match unsafe { Retained::retain(content) } {
                Some(c) => Ok(c),
                None => Err(unsafe { Retained::retain(error) }),
            };
            let _ = tx.send(Reply(reply));
        },
    );
    // SAFETY: the block matches the declared completion-handler signature.
    unsafe {
        SCShareableContent::getShareableContentExcludingDesktopWindows_onScreenWindowsOnly_completionHandler(
            false, true, &block,
        );
    }
    match rx.recv_timeout(REPLY_TIMEOUT) {
        Ok(Reply(Ok(content))) => Ok(content),
        Ok(Reply(Err(error))) => Err(capture_error(error)),
        Err(_) => Err(os("screenshot", "ScreenCaptureKit did not answer")),
    }
}

fn capture_image(
    filter: &SCContentFilter,
    config: &SCStreamConfiguration,
) -> Result<CFRetained<CGImage>> {
    let (tx, rx) = mpsc::channel();
    let block = RcBlock::new(move |image: *mut CGImage, error: *mut NSError| {
        let reply = match NonNull::new(image) {
            // SAFETY: valid for the callback; retaining keeps it alive afterwards.
            Some(image) => Ok(unsafe { CFRetained::retain(image) }),
            None => Err(unsafe { Retained::retain(error) }),
        };
        let _ = tx.send(Reply(reply));
    });
    // SAFETY: valid filter and configuration; the block matches the declared signature.
    unsafe {
        SCScreenshotManager::captureImageWithFilter_configuration_completionHandler(
            filter,
            config,
            Some(&block),
        );
    }
    match rx.recv_timeout(REPLY_TIMEOUT) {
        Ok(Reply(Ok(image))) => Ok(image),
        Ok(Reply(Err(error))) => Err(capture_error(error)),
        Err(_) => Err(os("screenshot", "ScreenCaptureKit did not answer")),
    }
}

fn capture_error(error: Option<Retained<NSError>>) -> DriverError {
    match error {
        Some(e) if e.code() == USER_DECLINED => {
            DriverError::PermissionDenied(Permission::ScreenCapture)
        }
        Some(e) => os("screenshot", &e.localizedDescription().to_string()),
        None => os("screenshot", "no image"),
    }
}

fn encode_jpeg(image: &CGImage) -> Result<Vec<u8>> {
    let failed = || os("screenshot", "JPEG encoding failed");
    let data = CFMutableData::new(None, 0).ok_or_else(failed)?;
    let jpeg = CFString::from_static_str("public.jpeg");
    // SAFETY: valid mutable data and type identifier; one image is added below.
    let dest =
        unsafe { CGImageDestination::with_data(&data, &jpeg, 1, None) }.ok_or_else(failed)?;
    let quality = CFNumber::new_f64(JPEG_QUALITY);
    // SAFETY: reading an immutable framework constant.
    let key = unsafe { kCGImageDestinationLossyCompressionQuality };
    let properties = CFDictionary::<CFString, CFNumber>::from_slices(&[key], &[&quality]);
    // SAFETY: the dictionary holds the documented key and value types.
    unsafe { dest.add_image(image, Some(properties.as_opaque())) };
    // SAFETY: one image was added.
    if !unsafe { dest.finalize() } {
        return Err(failed());
    }
    Ok(data.to_vec())
}

fn os(operation: &'static str, message: &str) -> DriverError {
    DriverError::Os {
        operation,
        message: message.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::{fit, normalize_rect_against_bounds, screenshot};
    use driver::{CapturePolicy, Rect, ScreenshotRequest};

    #[test]
    fn fit_scales_the_long_edge_down_only() {
        assert_eq!(fit(2940.0, 1912.0, 1568), (1568, 1020));
        assert_eq!(fit(1000.0, 3000.0, 1568), (523, 1568));
        assert_eq!(fit(800.0, 600.0, 1568), (800, 600));
    }

    #[test]
    fn normalize_rect_clamps_to_display_bounds() {
        let bounds = (0.0, 0.0, 1920.0, 1080.0);
        assert_eq!(
            normalize_rect_against_bounds((0.0, 0.0, 960.0, 1080.0), bounds),
            Rect {
                x: 0.0,
                y: 0.0,
                width: 0.5,
                height: 1.0,
            }
        );
        // Window overhanging off-screen to the left and bottom is clamped cleanly.
        assert_eq!(
            normalize_rect_against_bounds((-480.0, 540.0, 960.0, 1080.0), bounds),
            Rect {
                x: 0.0,
                y: 0.5,
                width: 0.25,
                height: 0.5,
            }
        );
    }

    /// Requires Screen Recording and a TextEdit window. Writes the allowed-only frame for the
    /// privacy ship gate's visual check, then proves that an empty allowlist returns no image.
    #[test]
    #[ignore]
    fn allowlist_capture_live() {
        let policy = CapturePolicy::default();
        policy.set(vec!["com.apple.TextEdit".into()]);
        let shot = screenshot(&ScreenshotRequest::default(), &policy).expect("allowed capture");
        std::fs::write("/tmp/tweakie-allowlist-test.jpg", shot.jpeg).unwrap();
        policy.set(vec!["com.example.no-such-app".into()]);
        assert!(screenshot(&ScreenshotRequest::default(), &policy).is_err());
        policy.set(vec![]);
        assert!(screenshot(&ScreenshotRequest::default(), &policy).is_err());
    }
}
