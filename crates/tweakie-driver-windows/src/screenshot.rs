//! One-shot monitor capture with Windows.Graphics.Capture.
//!
//! The frame comes from a free-threaded `Direct3D11CaptureFramePool`, polled with
//! `TryGetNextFrame`, so capture works from any thread without a dispatcher queue. The GPU texture
//! is copied to a staging texture, read as BGRA, converted to RGB, scaled so the long edge is at
//! most `ScreenshotRequest::max_dimension` (never upscaled), and encoded as JPEG at quality 80,
//! matching macOS. A `ScreenshotRequest::cursor_crop` is taken from the same full-resolution
//! frame, so one capture yields both images (ADR-0003).
//!
//! Tweakie's own windows are marked `WDA_EXCLUDEFROMCAPTURE` before the capture. The call is best
//! effort: it needs Windows 10 2004 or later, and the ask flow also captures before showing the
//! panel, so older systems still produce a useful image.
//!
//! Hardware D3D11 comes first with a WARP fallback. `E_ACCESSDENIED` is a real permission block and
//! maps to `PermissionDenied`; every other failure is an `Os` note with a short message.

use std::thread;
use std::time::{Duration, Instant};

use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{ExtendedColorType, RgbImage};
use tweakie_driver::{
    CursorCropRequest, DriverError, Permission, Result, Screenshot, ScreenshotCrop,
    ScreenshotRequest,
};
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem,
};
use windows::Graphics::DirectX::Direct3D11::{IDirect3DDevice, IDirect3DSurface};
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Foundation::{E_ACCESSDENIED, HMODULE, HWND, LPARAM, TRUE};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL, D3D_FEATURE_LEVEL_11_0,
    D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{IDXGIAdapter, IDXGIDevice};
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindowThreadProcessId, IsWindowVisible, SetWindowDisplayAffinity,
    WDA_EXCLUDEFROMCAPTURE,
};
use windows::core::{BOOL, Interface, factory};

use crate::screen;

const JPEG_QUALITY: u8 = 80;
const FRAME_TIMEOUT: Duration = Duration::from_secs(2);
const FRAME_POLL: Duration = Duration::from_millis(16);
const FEATURE_LEVELS: [D3D_FEATURE_LEVEL; 2] = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];

pub(crate) fn screenshot(request: &ScreenshotRequest) -> Result<Screenshot> {
    let (monitor, _) = screen::monitor_rect(request.display)
        .ok_or_else(|| os("screenshot", "no monitor to capture".into()))?;

    exclude_own_windows();
    ensure_winrt();

    let (rgb, width, height) = capture(monitor, request.include_cursor)?;
    let image = RgbImage::from_raw(width, height, rgb)
        .ok_or_else(|| os("screenshot", "capture produced an invalid buffer".into()))?;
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

/// Hide Tweakie's own top-level windows from capture. Best effort; the ask flow also captures
/// before the panel appears.
fn exclude_own_windows() {
    // SAFETY: the callback only reads window state and sets a display affinity on our own windows.
    unsafe {
        let _ = EnumWindows(Some(exclude_window), LPARAM(0));
    }
}

unsafe extern "system" fn exclude_window(window: HWND, _: LPARAM) -> BOOL {
    let mut pid = 0u32;
    // SAFETY: `pid` is a valid out-pointer.
    unsafe { GetWindowThreadProcessId(window, Some(&mut pid)) };
    if pid == std::process::id() && unsafe { IsWindowVisible(window) }.as_bool() {
        // SAFETY: best effort; older Windows builds do not support this affinity.
        let _ = unsafe { SetWindowDisplayAffinity(window, WDA_EXCLUDEFROMCAPTURE) };
    }
    TRUE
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
    fn converts_a_padded_bgra_row_to_rgb() {
        // Two pixels, followed by two bytes of row padding.
        let row = [0x10, 0x20, 0x30, 0xFF, 0x40, 0x50, 0x60, 0xFF, 0xAA, 0xBB];
        let mut rgb = [0u8; 6];
        bgra_row_to_rgb(&row[..8], &mut rgb);
        assert_eq!(rgb, [0x30, 0x20, 0x10, 0x60, 0x50, 0x40]);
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

    #[test]
    #[ignore = "captures the screen; needs an interactive desktop session"]
    fn screenshot_live() {
        let shot = screenshot(&ScreenshotRequest::default()).expect("screenshot");
        println!("{shot:?}");
        assert!(shot.jpeg.starts_with(&[0xFF, 0xD8]));
        assert!(shot.jpeg.ends_with(&[0xFF, 0xD9]));
        assert!(shot.width <= 1568 && shot.height <= 1568);
        assert_ne!(shot.display.0, 0);
    }
}
