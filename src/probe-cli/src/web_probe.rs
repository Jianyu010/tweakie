//! A one-shot accessibility probe for a foreground browser (#550).
//!
//! The driver's selection read returns text or `None`, which cannot tell an empty selection from a
//! missing text pattern. This probe owns a small UI Automation client of its own and reports which
//! pattern the focused element exposes, how many ranges it selects and how much document text it
//! can return within a fixed cap. It reads only: no focus, selection, scroll or clipboard change.
//! The text itself never leaves this module; callers see counts.

/// What the focused element exposed on this run.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum PatternMode {
    Text,
    Text2,
    NoPattern,
    NoFocus,
    CrossProcess,
    Password,
    #[default]
    Failed,
}

impl PatternMode {
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Text => "text pattern",
            Self::Text2 => "text pattern 2",
            Self::NoPattern => "no text pattern",
            Self::NoFocus => "no focused element",
            Self::CrossProcess => "focused element in another process",
            Self::Password => "password field",
            Self::Failed => "probe failed",
        }
    }

    pub(crate) const fn present(self) -> bool {
        matches!(self, Self::Text | Self::Text2)
    }
}

/// Counts from one probe. `detail` carries a platform error, never page content.
#[derive(Clone, Debug, Default)]
pub(crate) struct PatternReport {
    pub mode: PatternMode,
    pub selection_ranges: usize,
    pub selected_chars: usize,
    pub document_chars: usize,
    pub detail: String,
}

/// How much document text a probe may ask for. The adapter will choose its own bound; this one
/// only proves the range is readable.
pub(crate) const DOCUMENT_PROBE_CHARS: usize = 2_000;

/// The most selection ranges one probe reads. A provider can report a huge or corrupted range
/// count, and the consumer times out without stopping the worker, so the loop must be bounded.
pub(crate) const MAX_SELECTION_RANGES: usize = 16;

mod platform {
    use std::ffi::c_void;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{self, Receiver, Sender};
    use std::thread;
    use std::time::Duration;

    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
        CoUninitialize,
    };
    use windows::Win32::System::Ole::{
        SafeArrayDestroy, SafeArrayGetElement, SafeArrayGetLBound, SafeArrayGetUBound,
    };
    use windows::Win32::UI::Accessibility::{
        CUIAutomation8, IUIAutomation, IUIAutomation2, IUIAutomationElement,
        IUIAutomationTextPattern, IUIAutomationTextPattern2, UIA_TextPattern2Id, UIA_TextPatternId,
    };
    use windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;
    use windows::core::{IUnknown, Interface};

    use super::{DOCUMENT_PROBE_CHARS, PatternMode, PatternReport};

    const REPLY_TIMEOUT: Duration = Duration::from_secs(5);

    enum Request {
        Probe {
            pid: u32,
            reply: Sender<PatternReport>,
        },
        Stop,
    }

    /// A dedicated UI Automation client. COM objects are apartment-bound, so one worker thread
    /// creates and owns the client; callers only send a pid and wait for counts.
    pub(crate) struct PatternProbe {
        tx: Sender<Request>,
        /// Set once a run timed out or the worker vanished. A stuck provider would otherwise
        /// make every later run wait the full timeout behind the same unanswered request.
        dead: AtomicBool,
    }

    impl PatternProbe {
        pub(crate) fn new() -> Result<Self, String> {
            let (tx, rx) = mpsc::channel();
            let (ready_tx, ready_rx) = mpsc::sync_channel(1);
            thread::Builder::new()
                .name("web-probe-uia".into())
                .spawn(move || worker(rx, ready_tx))
                .map_err(|error| format!("could not start the probe worker: {error}"))?;
            // A worker that hangs before it is ready must not block the gate forever.
            match ready_rx.recv_timeout(REPLY_TIMEOUT) {
                Ok(Ok(())) => Ok(Self {
                    tx,
                    dead: AtomicBool::new(false),
                }),
                Ok(Err(error)) => Err(error),
                Err(_) => Err("the probe worker did not become ready within 5 s".into()),
            }
        }

        pub(crate) fn probe(&self, pid: u32) -> PatternReport {
            if self.dead.load(Ordering::Acquire) {
                return failed("the probe stopped answering an earlier run");
            }
            let (reply, answer) = mpsc::channel();
            if self.tx.send(Request::Probe { pid, reply }).is_err() {
                self.dead.store(true, Ordering::Release);
                return failed("the probe worker is gone");
            }
            match answer.recv_timeout(REPLY_TIMEOUT) {
                Ok(report) => report,
                Err(_) => {
                    self.dead.store(true, Ordering::Release);
                    failed("the probe did not answer within 5 s")
                }
            }
        }
    }

    impl Drop for PatternProbe {
        fn drop(&mut self) {
            let _ = self.tx.send(Request::Stop);
        }
    }

    fn failed(detail: &str) -> PatternReport {
        PatternReport {
            mode: PatternMode::Failed,
            detail: detail.into(),
            ..PatternReport::default()
        }
    }

    fn worker(rx: Receiver<Request>, ready: mpsc::SyncSender<Result<(), String>>) {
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
            drop(automation);
            // SAFETY: balances CoInitializeEx.
            unsafe { CoUninitialize() };
            return;
        }
        while let Ok(request) = rx.recv() {
            match request {
                Request::Probe { pid, reply } => {
                    // A provider panic must not kill later runs.
                    let report = catch_unwind(AssertUnwindSafe(|| query(&automation, pid)))
                        .unwrap_or_else(|_| failed("the accessibility probe panicked"));
                    let _ = reply.send(report);
                }
                Request::Stop => break,
            }
        }
        drop(automation);
        // SAFETY: balances CoInitializeEx on this thread.
        unsafe { CoUninitialize() };
    }

    /// Timeouts and no focus changes, matching the driver's client.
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

    fn query(automation: &IUIAutomation, pid: u32) -> PatternReport {
        // SAFETY: reads the focused element from a live client; no state is changed.
        let focused = match unsafe { automation.GetFocusedElement() } {
            Ok(focused) => focused,
            Err(error)
                if error.code().0 as u32
                    == windows::Win32::UI::Accessibility::UIA_E_ELEMENTNOTAVAILABLE =>
            {
                return report(PatternMode::NoFocus, None);
            }
            Err(error) => return failed(&format!("GetFocusedElement failed: {error}")),
        };
        match belongs_to(automation, &focused, pid) {
            Ok(true) => {}
            // Another process owns the focus; that is a finding, not a probe failure.
            Ok(false) => return report(PatternMode::CrossProcess, None),
            // The walk broke before it could place the focus, so the focus cannot be blamed.
            Err(error) => return failed(&format!("the accessibility walk failed: {error}")),
        }
        // A password field must not be read even when it exposes a text pattern.
        let password = match unsafe { focused.CurrentIsPassword() } {
            Ok(password) => password.as_bool(),
            Err(_) => true,
        };
        if password {
            return report(PatternMode::Password, None);
        }
        // SAFETY: pattern lookups on a live element; a provider may expose only one of the two.
        if let Ok(pattern) =
            unsafe { focused.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId) }
        {
            return report(PatternMode::Text, Some(&pattern));
        }
        if let Ok(pattern) =
            unsafe { focused.GetCurrentPatternAs::<IUIAutomationTextPattern2>(UIA_TextPattern2Id) }
        {
            return report(PatternMode::Text2, Some(&pattern));
        }
        report(PatternMode::NoPattern, None)
    }

    /// The selected ranges and the readable document range, counted only.
    fn report(mode: PatternMode, pattern: Option<&IUIAutomationTextPattern>) -> PatternReport {
        let mut report = PatternReport {
            mode,
            ..PatternReport::default()
        };
        let Some(pattern) = pattern else {
            return report;
        };
        // A failed provider call must not read as an empty selection or an empty document; the
        // first error is carried out so the gate can tell the two apart.
        let mut failures: Vec<String> = Vec::new();
        // SAFETY: reads from a live pattern; no copy, focus or scroll is triggered.
        match unsafe { pattern.GetSelection() } {
            Ok(ranges) => {
                // A failed count must not read as an empty selection; it is the same kind of
                // provider error the range reads below carry out.
                match unsafe { ranges.Length() } {
                    Ok(length) => {
                        report.selection_ranges =
                            (length.max(0) as usize).min(super::MAX_SELECTION_RANGES);
                    }
                    Err(error) => {
                        failures.push(format!("the selection range count failed: {error}"))
                    }
                }
                for index in 0..report.selection_ranges {
                    let range = match unsafe { ranges.GetElement(index as i32) } {
                        Ok(range) => range,
                        Err(error) => {
                            failures.push(format!("selection range {index} failed: {error}"));
                            continue;
                        }
                    };
                    match unsafe { range.GetText(DOCUMENT_PROBE_CHARS as i32) } {
                        Ok(text) => report.selected_chars += text.to_string().chars().count(),
                        Err(error) => {
                            failures.push(format!("selection range {index} text failed: {error}"));
                        }
                    }
                }
            }
            Err(error) => failures.push(format!("GetSelection failed: {error}")),
        }
        // SAFETY: reads the document range, capped; no state is changed.
        match unsafe { pattern.DocumentRange() } {
            Ok(range) => match unsafe { range.GetText(DOCUMENT_PROBE_CHARS as i32) } {
                Ok(text) => report.document_chars = text.to_string().chars().count(),
                Err(error) => failures.push(format!("document range text failed: {error}")),
            },
            Err(error) => failures.push(format!("DocumentRange failed: {error}")),
        }
        report.detail = failures.join("; ");
        report
    }

    /// The element's runtime id as dotted integers, when the provider reports one. Only used to
    /// tell the desktop root, where the walk normally ends, apart from a broken provider.
    fn runtime_id(element: &IUIAutomationElement) -> Option<String> {
        // SAFETY: reads the element's runtime id; the returned array is freed below.
        let array = unsafe { element.GetRuntimeId() }.ok()?;
        if array.is_null() {
            return None;
        }
        let mut parts = Vec::new();
        // SAFETY: `array` is a live one-dimensional SAFEARRAY owned by this call.
        let bounds = unsafe { (SafeArrayGetLBound(array, 1), SafeArrayGetUBound(array, 1)) };
        if let (Ok(lower), Ok(upper)) = bounds {
            // A runtime id is short; cap an unexpected giant array instead of looping over it.
            for index in lower..=upper.min(lower.saturating_add(15)) {
                let mut value = 0i32;
                // SAFETY: the index is within the bounds read above and the output is an i32.
                if unsafe {
                    SafeArrayGetElement(array, &index, (&mut value as *mut i32).cast::<c_void>())
                }
                .is_ok()
                {
                    parts.push(value.to_string());
                }
            }
        }
        // SAFETY: `GetRuntimeId` returns a new array; this call releases it exactly once.
        let _ = unsafe { SafeArrayDestroy(array) };
        (!parts.is_empty()).then(|| parts.join("."))
    }

    /// The focused element must be the checked browser's: the browser process itself, an element
    /// inside one of its windows, or a renderer element whose parent chain reaches one. Chromium's
    /// page content runs in a helper process and reports no window handle of its own, so the walk
    /// is what ties it to the browser the user is looking at.
    fn belongs_to(
        automation: &IUIAutomation,
        element: &IUIAutomationElement,
        pid: u32,
    ) -> windows::core::Result<bool> {
        // A walker that cannot be created is a client failure, not evidence that another
        // process owns the focus.
        let walker = unsafe { automation.RawViewWalker() }?;
        // The desktop root's id is what tells the walk's ordinary end apart from a provider
        // failure once `GetParentElement` reports no parent.
        // SAFETY: reads the desktop root from a live client; no state is changed.
        let root_id = unsafe { automation.GetRootElement() }
            .ok()
            .and_then(|root| runtime_id(&root));
        let mut current = Some(element.clone());
        // Real trees are a handful deep; the cap only bounds a provider that misreports parents.
        for _ in 0..30 {
            let Some(element) = current else {
                break;
            };
            // SAFETY: reads a property of a live element; no state is changed.
            let element_pid = unsafe { element.CurrentProcessId() }
                .ok()
                .and_then(|element_pid| u32::try_from(element_pid).ok());
            if element_pid == Some(pid) {
                return Ok(true);
            }
            // SAFETY: reads a property of a live element; no state is changed.
            if let Ok(window) = (unsafe { element.CurrentNativeWindowHandle() })
                && window != HWND(std::ptr::null_mut())
            {
                let mut owner = 0u32;
                // SAFETY: plain state query on a window handle the element reported.
                unsafe { GetWindowThreadProcessId(window, Some(&mut owner)) };
                if owner == pid {
                    return Ok(true);
                }
                // A top-level window of another process answers the walk.
                return Ok(false);
            }
            // SAFETY: reads the parent from a live walker; no state is changed.
            let parent = match unsafe { walker.GetParentElement(&element) } {
                Ok(parent) => parent,
                Err(error) => {
                    // Some providers expose no window handle on any ancestor, so the walk ends
                    // at the desktop root: the focus is not the checked browser's, and that is
                    // an answer. Any other break stays an error, so a provider fault is not
                    // misread as another app's focus.
                    let at_root = runtime_id(&element)
                        .is_some_and(|id| root_id.as_deref() == Some(id.as_str()));
                    return if at_root { Ok(false) } else { Err(error) };
                }
            };
            current = Some(parent);
        }
        Ok(false)
    }
}

pub(crate) use platform::PatternProbe;
