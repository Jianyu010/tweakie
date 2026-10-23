//! UI Automation: the selected text and the browser address bar.
//!
//! COM objects are apartment-bound, so one lazily started worker thread owns the
//! `IUIAutomation` client; callers only send it a request and wait for an owned value. This keeps
//! the driver usable from any thread (the `OsDriver` contract) without leaking COM pointers.
//!
//! The worker sets UI Automation's connection and transaction timeouts and turns off
//! `AutoSetFocus`, so a slow or hung provider cannot focus a control behind the user's back. Each
//! request runs under `catch_unwind`: a panic replies with an error and the worker keeps serving.
//! A caller that times out drops the worker handle; a later request starts a fresh one, bounded by
//! a live-worker cap so a provider that never returns cannot leak a thread per capture.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

use tweakie_driver::{DriverError, Result};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Accessibility::{
    CUIAutomation8, IUIAutomation, IUIAutomation2, IUIAutomationElement, IUIAutomationElementArray,
    IUIAutomationTextPattern, IUIAutomationTextPattern2, IUIAutomationValuePattern,
    TreeScope_Descendants, UIA_ControlTypePropertyId, UIA_EditControlTypeId, UIA_TextPattern2Id,
    UIA_TextPatternId, UIA_ValuePatternId,
};
use windows::core::{BOOL, IUnknown, Interface};

use crate::browser::{self, Candidate};

const START_TIMEOUT: Duration = Duration::from_secs(3);
const SELECTED_TEXT_TIMEOUT: Duration = Duration::from_secs(5);
const BROWSER_URL_TIMEOUT: Duration = Duration::from_secs(10);
/// Chromium builds its accessibility tree on the first UI Automation query; give it three tries.
const BROWSER_URL_ATTEMPTS: [(usize, u64); 3] = [(0, 0), (1, 200), (2, 400)];
const MAX_VALUE_CHARS: usize = 8192;
/// A selection is sent to the model, so cap it like the URL value instead of forwarding a whole
/// document from Ctrl+A. The budget is bytes, not characters.
const MAX_SELECTED_BYTES: usize = 16 * 1024;
/// Stop looking at Edit controls once the candidate set is this large; address bars rank among the
/// first controls in the window anyway.
const MAX_CANDIDATES: usize = 16;
/// A page can expose thousands of Edit controls. Only the first slice is inspected, and only its
/// top part, before the expensive per-control reads.
const MAX_SCAN_ELEMENTS: i32 = 256;
/// A wedged worker cannot be stopped, so at most one replacement may exist while it drains.
const MAX_LIVE_WORKERS: usize = 2;

/// The UI Automation worker handle, started on first use.
#[derive(Debug, Default)]
pub(crate) struct Uia {
    worker: Mutex<Option<Sender<Request>>>,
    /// Serves one request at a time: the single COM worker handles them in order, and a caller
    /// must not count time spent queued behind an earlier request against its own timeout.
    gate: Mutex<()>,
    /// Workers that have not exited yet, including ones abandoned after a timeout.
    live: Arc<AtomicUsize>,
}

enum Request {
    SelectedText(Sender<Result<Option<String>>>),
    BrowserUrl {
        window: isize,
        reply: Sender<Result<Option<String>>>,
    },
}

impl Uia {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn selected_text(&self) -> Result<Option<String>> {
        self.request(
            Request::SelectedText,
            SELECTED_TEXT_TIMEOUT,
            "selected_text",
        )
    }

    pub(crate) fn browser_url(&self, window: isize) -> Result<Option<String>> {
        self.request(
            |reply| Request::BrowserUrl { window, reply },
            BROWSER_URL_TIMEOUT,
            "browser_url",
        )
    }

    fn request(
        &self,
        make: impl FnOnce(Sender<Result<Option<String>>>) -> Request,
        timeout: Duration,
        operation: &'static str,
    ) -> Result<Option<String>> {
        // Serialize callers so the timeout below starts when this request can actually run, not
        // while it waits behind another one. A wedged request still releases the gate after its
        // own timeout, when the caller resets the worker.
        let _gate = lock(&self.gate);
        let worker = self.worker().map_err(|message| os(operation, message))?;
        let (reply_tx, reply_rx) = mpsc::channel();
        if worker.send(make(reply_tx)).is_err() {
            self.reset();
            return Err(os(
                operation,
                "the UI Automation worker is not running".into(),
            ));
        }
        match reply_rx.recv_timeout(timeout) {
            Ok(result) => result,
            Err(_) => {
                // Start over on the next call, but `MAX_LIVE_WORKERS` caps abandoned workers while
                // the wedged one drains.
                self.reset();
                Err(os(operation, "UI Automation did not answer".into()))
            }
        }
    }

    fn worker(&self) -> std::result::Result<Sender<Request>, String> {
        let mut slot = lock(&self.worker);
        if let Some(worker) = slot.as_ref() {
            return Ok(worker.clone());
        }

        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let (tx, rx) = mpsc::channel();
        if self.live.fetch_add(1, Ordering::SeqCst) >= MAX_LIVE_WORKERS {
            self.live.fetch_sub(1, Ordering::SeqCst);
            return Err("UI Automation is busy with a provider that has not returned".into());
        }
        let live = self.live.clone();
        let result = match thread::Builder::new()
            .name("tweakie-uia".into())
            .spawn(move || {
                let _guard = LiveGuard(live);
                worker_main(rx, ready_tx)
            }) {
            Err(error) => {
                self.live.fetch_sub(1, Ordering::SeqCst);
                Err(format!("could not start the UI Automation thread: {error}"))
            }
            Ok(_) => match ready_rx.recv_timeout(START_TIMEOUT) {
                Ok(Ok(())) => Ok(tx),
                Ok(Err(message)) => Err(message),
                Err(_) => Err("UI Automation did not start".into()),
            },
        };
        if let Ok(worker) = &result {
            *slot = Some(worker.clone());
        }
        result
    }

    fn reset(&self) {
        *lock(&self.worker) = None;
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

/// Keeps the live-worker count accurate when a worker exits for any reason.
struct LiveGuard(Arc<AtomicUsize>);

impl Drop for LiveGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

fn worker_main(rx: Receiver<Request>, ready: mpsc::SyncSender<std::result::Result<(), String>>) {
    // SAFETY: a fresh thread with no COM apartment; MTA is what UI Automation wants here.
    let initialized = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    if initialized.is_err() {
        let _ = ready.send(Err(format!("CoInitializeEx failed: {initialized:?}")));
        return;
    }

    // SAFETY: CUIAutomation8 is an in-process COM class; `None` asks for a local instance.
    let automation = match unsafe {
        CoCreateInstance::<_, IUIAutomation>(
            &CUIAutomation8,
            None::<&IUnknown>,
            CLSCTX_INPROC_SERVER,
        )
    } {
        Ok(automation) => automation,
        Err(error) => {
            let _ = ready.send(Err(format!(
                "could not create the UI Automation client: {error}"
            )));
            // SAFETY: balances the successful CoInitializeEx above.
            unsafe { CoUninitialize() };
            return;
        }
    };
    harden(&automation);

    if ready.send(Ok(())).is_err() {
        // The caller stopped waiting; do not serve requests nobody can send. Release the COM
        // client before uninitializing the apartment.
        drop(automation);
        // SAFETY: balances CoInitializeEx.
        unsafe { CoUninitialize() };
        return;
    }

    while let Ok(request) = rx.recv() {
        serve(&automation, request);
    }
    // COM pointers must be released before their apartment is uninitialized.
    drop(automation);
    // SAFETY: balances CoInitializeEx on this thread.
    unsafe { CoUninitialize() };
}

/// Timeouts and no focus changes. Every setter is best effort; older clients may not support it.
fn harden(automation: &IUIAutomation) {
    let Ok(automation) = automation.cast::<IUIAutomation2>() else {
        return;
    };
    // SAFETY: setters on a live client created above.
    unsafe {
        let _ = automation.SetTransactionTimeout(2_000);
        let _ = automation.SetConnectionTimeout(1_000);
        let _ = automation.SetAutoSetFocus(false);
    }
}

fn serve(automation: &IUIAutomation, request: Request) {
    match request {
        Request::SelectedText(reply) => {
            // A panic must not unwind through the worker loop or kill later captures.
            let result = catch_unwind(AssertUnwindSafe(|| selected_text(automation)))
                .unwrap_or_else(|_| Err(os("selected_text", "UI Automation panicked".into())));
            let _ = reply.send(result);
        }
        Request::BrowserUrl { window, reply } => {
            let result = catch_unwind(AssertUnwindSafe(|| browser_url(automation, window)))
                .unwrap_or_else(|_| Err(os("browser_url", "UI Automation panicked".into())));
            let _ = reply.send(result);
        }
    }
}

fn selected_text(automation: &IUIAutomation) -> Result<Option<String>> {
    // SAFETY: reads the focused element from a live client; no state is changed.
    let focused = match unsafe { automation.GetFocusedElement() } {
        Ok(focused) => focused,
        Err(error)
            if error.code().0 as u32
                == windows::Win32::UI::Accessibility::UIA_E_ELEMENTNOTAVAILABLE =>
        {
            return Ok(None);
        }
        Err(error) => {
            return Err(os(
                "selected_text",
                format!("GetFocusedElement failed: {error}"),
            ));
        }
    };

    // A password selection must never reach the model, even if the provider exposes TextPattern.
    if is_password(&focused) {
        return Ok(None);
    }

    // SAFETY: pattern lookups on a live element. A provider may expose only one of the two.
    if let Ok(pattern) =
        unsafe { focused.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId) }
    {
        return text_selection(&pattern);
    }
    if let Ok(pattern) =
        unsafe { focused.GetCurrentPatternAs::<IUIAutomationTextPattern2>(UIA_TextPattern2Id) }
    {
        return text_selection(&pattern);
    }
    Ok(None)
}

/// Collect the selected ranges. No text pattern or an empty selection is `Ok(None)`.
fn text_selection(pattern: &IUIAutomationTextPattern) -> Result<Option<String>> {
    // SAFETY: reads the selection from a live pattern; no copy or focus is triggered.
    let Ok(ranges) = (unsafe { pattern.GetSelection() }) else {
        return Ok(None);
    };
    let Ok(count) = (unsafe { ranges.Length() }) else {
        return Ok(None);
    };
    let mut parts = Vec::new();
    for index in 0..count {
        let Ok(range) = (unsafe { ranges.GetElement(index) }) else {
            continue;
        };
        let Ok(text) = (unsafe { range.GetText(MAX_SELECTED_BYTES as i32) }) else {
            continue;
        };
        let text = text.to_string();
        if !text.trim().is_empty() {
            parts.push(text);
        }
    }
    Ok(join_selection(&parts))
}

fn join_selection(parts: &[String]) -> Option<String> {
    let mut text = String::new();
    for part in parts {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if text.len() >= MAX_SELECTED_BYTES {
            break;
        }
        if !text.is_empty() {
            if text.len() + 1 > MAX_SELECTED_BYTES {
                break;
            }
            text.push('\n');
        }
        for character in part.chars() {
            if text.len() + character.len_utf8() > MAX_SELECTED_BYTES {
                break;
            }
            text.push(character);
        }
    }
    (!text.is_empty()).then_some(text)
}

fn browser_url(automation: &IUIAutomation, window: isize) -> Result<Option<String>> {
    let window = HWND(window as *mut core::ffi::c_void);
    for (attempt, delay) in BROWSER_URL_ATTEMPTS {
        if delay > 0 {
            thread::sleep(Duration::from_millis(delay));
        }
        match scan(automation, window) {
            Ok(Some(url)) => return Ok(Some(url)),
            Ok(None) => {}
            // A transient failure (for example a window still settling) is retried; if the last
            // attempt fails, report it. A later successful scan that finds nothing is `None`.
            Err(error) if attempt + 1 == BROWSER_URL_ATTEMPTS.len() => return Err(error),
            Err(_) => {}
        }
    }
    Ok(None)
}

fn scan(automation: &IUIAutomation, window: HWND) -> Result<Option<String>> {
    // SAFETY: reads the browser window's element; no state is changed.
    let root = unsafe { automation.ElementFromHandle(window) }.map_err(|error| {
        os(
            "browser_url",
            format!("could not open the browser window: {error}"),
        )
    })?;

    let condition = unsafe {
        automation.CreatePropertyCondition(
            UIA_ControlTypePropertyId,
            &VARIANT::from(UIA_EditControlTypeId.0),
        )
    }
    .map_err(|error| {
        os(
            "browser_url",
            format!("could not build a UIA condition: {error}"),
        )
    })?;
    // FindAll returns the window's Edit controls in one provider call; the 256-element cap below
    // bounds the per-control property reads, not the provider's enumeration. A TreeWalker cap
    // would stop earlier but can skip the omnibox when web content precedes the browser UI.
    let edits = unsafe { root.FindAll(TreeScope_Descendants, &condition) }.map_err(|error| {
        os(
            "browser_url",
            format!("could not search the window: {error}"),
        )
    })?;
    let window_rect = rect(unsafe { root.CurrentBoundingRectangle() }.unwrap_or_default());

    // Browsers put the toolbar at the top of the window; page content can expose hundreds of Edit
    // controls. Read geometry first and only collect controls that already pass the
    // locale-independent hint and URL-shape gate, so page fields cannot exhaust the candidate cap.
    // The second pass covers browsers configured with a bottom address bar (e.g. Vivaldi).
    for top_half in [true, false] {
        let candidates = collect_candidates(&edits, window_rect, top_half);
        if let Some(url) = browser::choose_url(&candidates, window_rect) {
            return Ok(Some(url));
        }
    }
    Ok(None)
}

fn collect_candidates(
    edits: &IUIAutomationElementArray,
    window_rect: browser::Rect,
    top_half: bool,
) -> Vec<Candidate> {
    if window_rect.height() == 0 && !top_half {
        return Vec::new();
    }
    let count = unsafe { edits.Length() }
        .unwrap_or(0)
        .min(MAX_SCAN_ELEMENTS);
    let toolbar_bottom = window_rect.top + window_rect.height() / 2;
    let mut candidates = Vec::new();
    for index in 0..count {
        if candidates.len() >= MAX_CANDIDATES {
            break;
        }
        let Ok(element) = (unsafe { edits.GetElement(index) }) else {
            continue;
        };
        let bounds = rect(unsafe { element.CurrentBoundingRectangle() }.unwrap_or_default());
        if window_rect.height() > 0 {
            let in_top = bounds.top <= toolbar_bottom;
            if in_top != top_half {
                continue;
            }
        }
        let automation_id = property(unsafe { element.CurrentAutomationId() });
        let class_name = property(unsafe { element.CurrentClassName() });
        if !browser::has_id_hint_text(&automation_id, &class_name) {
            continue;
        }
        if is_password(&element) {
            continue;
        }
        if unsafe { element.CurrentIsOffscreen() }.is_ok_and(|offscreen| offscreen.as_bool()) {
            continue;
        }
        let value = read_value(&element);
        if value.is_empty() || !value_within_cap(&value) || !browser::is_url_like(&value) {
            continue;
        }
        candidates.push(Candidate {
            value,
            automation_id,
            class_name,
            name: property(unsafe { element.CurrentName() }),
            rect: bounds,
        });
    }
    candidates
}

fn read_value(element: &IUIAutomationElement) -> String {
    // SAFETY: reads the Edit's value; the address bar exposes it through ValuePattern.
    if let Ok(pattern) =
        unsafe { element.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId) }
        && let Ok(value) = unsafe { pattern.CurrentValue() }
    {
        return value.to_string();
    }
    // SAFETY: fallback for providers that expose text but not a value.
    if let Ok(pattern) =
        unsafe { element.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId) }
        && let Ok(range) = unsafe { pattern.DocumentRange() }
        && let Ok(text) = unsafe { range.GetText(MAX_VALUE_CHARS as i32) }
    {
        return text.to_string();
    }
    String::new()
}

fn property(value: windows::core::Result<windows::core::BSTR>) -> String {
    value.map(|value| value.to_string()).unwrap_or_default()
}

/// Whether a control is a password field. A failed property read counts as a password: text we
/// cannot prove is safe must never reach the model.
fn is_password(element: &IUIAutomationElement) -> bool {
    // SAFETY: reads a property; no state is changed.
    password_guard(unsafe { element.CurrentIsPassword() })
}

fn password_guard(result: windows::core::Result<BOOL>) -> bool {
    match result {
        Ok(password) => password.as_bool(),
        Err(_) => true,
    }
}

/// The value cap is a character count; `str::len` would measure UTF-8 bytes and reject long
/// non-ASCII URLs early.
fn value_within_cap(value: &str) -> bool {
    value.chars().count() <= MAX_VALUE_CHARS
}

fn rect(value: RECT) -> browser::Rect {
    browser::Rect {
        left: value.left,
        top: value.top,
        right: value.right,
        bottom: value.bottom,
    }
}

fn os(operation: &'static str, message: String) -> DriverError {
    DriverError::Os { operation, message }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tweakie_driver::OsDriver;

    #[test]
    fn joins_non_empty_ranges() {
        assert_eq!(
            join_selection(&["one".into(), " two ".into(), String::new()]).as_deref(),
            Some("one\ntwo")
        );
        assert_eq!(join_selection(&[]), None);
        assert_eq!(join_selection(&["  ".into()]), None);
    }

    #[test]
    fn password_guard_fails_closed() {
        use windows::Win32::Foundation::E_FAIL;

        assert!(!password_guard(Ok(BOOL::from(false))));
        assert!(password_guard(Ok(BOOL::from(true))));
        assert!(password_guard(Err(windows::core::Error::from(E_FAIL))));
    }

    #[test]
    fn value_cap_counts_characters_not_bytes() {
        assert!(value_within_cap(&"中".repeat(MAX_VALUE_CHARS)));
        assert!(!value_within_cap(&"中".repeat(MAX_VALUE_CHARS + 1)));
    }

    #[test]
    fn truncates_a_large_selection_on_a_char_boundary() {
        let big = "中".repeat(MAX_SELECTED_BYTES);
        let text = join_selection(&[big]).expect("selection");
        assert!(text.len() <= MAX_SELECTED_BYTES);
        // 16 KiB is not divisible by the three bytes of '中', so the last character is dropped.
        assert!(text.len() > MAX_SELECTED_BYTES - 4);
        assert!(text.chars().all(|character| character == '中'));
    }

    #[test]
    #[ignore = "needs an interactive desktop with a text selection"]
    fn selected_text_live() {
        let driver = crate::WindowsDriver::new();
        println!("{:?}", driver.selected_text());
        assert!(driver.selected_text().is_ok());
    }

    /// A focused browser works, or pass `TWEAKIE_TEST_BROWSER_PID` to test a window that is not
    /// focused (the test console usually owns the foreground).
    #[test]
    #[ignore = "needs a supported browser window; set TWEAKIE_TEST_BROWSER_PID or focus one"]
    fn browser_url_live() {
        let driver = crate::WindowsDriver::new();
        let pid = std::env::var("TWEAKIE_TEST_BROWSER_PID")
            .ok()
            .and_then(|pid| pid.parse().ok())
            .or_else(|| driver.focused_app().ok().and_then(|app| app.pid));
        let Some(pid) = pid else {
            return;
        };
        let window = crate::process::window_for_process(pid).expect("a visible window for the pid");
        let url = driver
            .uia
            .browser_url(window.0 as isize)
            .expect("browser URL");
        println!("pid {pid} -> {url:?}");
        assert!(url.is_none_or(|url| url.contains('.') || url.contains(':')));
    }
}
