//! UI Automation: the selected text, the text caret, the browser address bar and the UI tree.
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

use std::collections::HashSet;
use std::ffi::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use driver::{
    CaretField, CaretRequest, DocumentText, DocumentTextMode, DocumentTextRequest, DriverError,
    ExpandedState, NodeAction, NodeActionKind, NodeActionResult, NodeExpectation, NodeId,
    NodeObservation, NodeRef, NodeState, PopupTree, PopupTreeRequest, Rect, Result,
    ScrollDirection, TextCaret, ToggleState, UiNode, UiRole, UiTreeRequest, snapshot_name_matches,
};
use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::Win32::System::Ole::{
    SafeArrayDestroy, SafeArrayGetElement, SafeArrayGetLBound, SafeArrayGetUBound,
};
use windows::Win32::System::Variant::{VARIANT, VT_BOOL};
use windows::Win32::UI::Accessibility::{
    CUIAutomation8, ExpandCollapseState as UiaExpandCollapseState, ExpandCollapseState_Collapsed,
    ExpandCollapseState_Expanded, ExpandCollapseState_LeafNode,
    ExpandCollapseState_PartiallyExpanded, IUIAutomation, IUIAutomation2, IUIAutomationCondition,
    IUIAutomationElement, IUIAutomationElementArray, IUIAutomationExpandCollapsePattern,
    IUIAutomationInvokePattern, IUIAutomationScrollItemPattern, IUIAutomationScrollPattern,
    IUIAutomationSelectionItemPattern, IUIAutomationTextPattern, IUIAutomationTextPattern2,
    IUIAutomationTextRange, IUIAutomationTogglePattern, IUIAutomationValuePattern,
    ScrollAmount_LargeDecrement, ScrollAmount_LargeIncrement, ScrollAmount_NoAmount,
    TextPatternRangeEndpoint_End, TextPatternRangeEndpoint_Start, TextUnit_Character,
    TextUnit_Line, ToggleState as UiaToggleState, ToggleState_Indeterminate, ToggleState_Off,
    ToggleState_On, TreeScope_Children, TreeScope_Descendants, UIA_ButtonControlTypeId,
    UIA_CheckBoxControlTypeId, UIA_ComboBoxControlTypeId, UIA_ControlTypePropertyId,
    UIA_CustomControlTypeId, UIA_DataGridControlTypeId, UIA_DataItemControlTypeId,
    UIA_DocumentControlTypeId, UIA_EditControlTypeId, UIA_ExpandCollapsePatternId,
    UIA_GroupControlTypeId, UIA_HyperlinkControlTypeId, UIA_ImageControlTypeId,
    UIA_InvokePatternId, UIA_IsReadOnlyAttributeId, UIA_ListControlTypeId,
    UIA_ListItemControlTypeId, UIA_MenuBarControlTypeId, UIA_MenuControlTypeId,
    UIA_MenuItemControlTypeId, UIA_PaneControlTypeId, UIA_RadioButtonControlTypeId,
    UIA_ScrollItemPatternId, UIA_ScrollPatternId, UIA_SelectionItemPatternId,
    UIA_SplitButtonControlTypeId, UIA_TabControlTypeId, UIA_TabItemControlTypeId,
    UIA_TableControlTypeId, UIA_TextControlTypeId, UIA_TextPattern2Id, UIA_TextPatternId,
    UIA_TogglePatternId, UIA_ToolBarControlTypeId, UIA_ToolTipControlTypeId, UIA_TreeControlTypeId,
    UIA_TreeItemControlTypeId, UIA_ValuePatternId, UIA_WindowControlTypeId,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GA_ROOT, GetAncestor, GetForegroundWindow, GetWindowThreadProcessId, IsWindow,
    SetForegroundWindow,
};
use windows::core::{BOOL, BSTR, IUnknown, Interface};

use crate::browser::{self, Candidate};

const START_TIMEOUT: Duration = Duration::from_secs(3);
const SELECTED_TEXT_TIMEOUT: Duration = Duration::from_secs(5);
const CARET_TIMEOUT: Duration = Duration::from_secs(4);
const BROWSER_TEXT_TIMEOUT: Duration = Duration::from_secs(6);
const BROWSER_URL_TIMEOUT: Duration = Duration::from_secs(10);
const UI_TREE_TIMEOUT: Duration = Duration::from_secs(10);
/// Naming the element under a click must not hold the input worker for long.
const ELEMENT_AT_TIMEOUT: Duration = Duration::from_secs(3);
/// Stop walking before the caller's timeout, so a slow provider yields a partial tree instead of
/// an error and the worker is free again for the next request.
const UI_TREE_WALK_BUDGET: Duration = Duration::from_secs(8);
/// A popup read waits for the menu window, then walks it inside the same budget.
const POPUP_TREE_TIMEOUT: Duration = Duration::from_secs(12);
/// A quiet action should stay low-latency: locate the node within this budget or refuse.
const NODE_ACTION_TIMEOUT: Duration = Duration::from_secs(5);
const NODE_ACTION_WALK_BUDGET: Duration = Duration::from_secs(3);
/// How long the caller waits for the best-effort observation after the action result is in. A
/// missed observation leaves its facets unknown; it never affects the action's outcome.
const NODE_OBSERVATION_TIMEOUT: Duration = Duration::from_millis(500);
/// The re-read value a set-value action reports back; the caller only compares it.
const MAX_ACTION_VALUE_CHARS: usize = driver::ACTION_VALUE_READ_CAP;
/// A type is verified against its own request, so its reads use the input window rather than
/// the shorter value-write cap.
const MAX_INPUT_VALUE_CHARS: usize = driver::MAX_INPUT_TEXT_CHARS;
/// Hard caps even when a caller asks for more: an accessibility tree can be enormous and every
/// node costs provider calls.
const MAX_TREE_DEPTH: u32 = 16;
const MAX_TREE_NODES: u32 = 4_000;
/// A node can report many direct children that are offscreen or unreadable. Inspect at most this
/// many beyond the node budget before giving up, so one wide node cannot spend thousands of
/// cross-process calls.
const MAX_OFFSCREEN_SCAN: u32 = 256;
const MAX_NODE_NAME_CHARS: usize = 512;
const MAX_NODE_VALUE_CHARS: usize = 2_048;
/// A provider-supplied `AutomationId` is embedded in every node id; cap it like a name so one
/// huge value cannot inflate the whole tree's identity strings.
const MAX_ID_CHARS: usize = 160;
/// Chromium builds its accessibility tree on the first UI Automation query; give it three tries.
const BROWSER_URL_ATTEMPTS: [(usize, u64); 3] = [(0, 0), (1, 200), (2, 400)];
const MAX_VALUE_CHARS: usize = 8192;
/// A selection is sent to the model, so cap it like the URL value instead of forwarding a whole
/// document from Ctrl+A. The budget is bytes, not characters.
const MAX_SELECTED_BYTES: usize = 16 * 1024;

/// The most document characters one browser text read returns; the adapter pages within it.
const MAX_BROWSER_DOCUMENT_CHARS: usize = 65_536;

/// How many document controls one browser window search tries to read before giving up. Every
/// document is ranked by visibility first, so this only bounds text reads, not which page wins.
const MAX_BROWSER_DOCUMENTS: usize = 64;
/// Stop looking at Edit controls once the candidate set is this large; address bars rank among the
/// first controls in the window anyway.
const MAX_CANDIDATES: usize = 16;
/// A page can expose thousands of Edit controls. Only the first slice is inspected, and only its
/// top part, before the expensive per-control reads.
const MAX_SCAN_ELEMENTS: i32 = 256;
/// A wedged worker cannot be stopped, so at most one replacement may exist while it drains.
const MAX_LIVE_WORKERS: usize = 2;
/// The hard cap on a requested line window. The Notepad adapter asks for 300; a caller cannot
/// make the provider return an unbounded line.
const MAX_CARET_LINE_CHARS: usize = 4_096;
/// Extra UTF-16 units fetched with the line so a terminator at the cap does not look like a
/// longer line.
const CARET_TEXT_SLACK: usize = 8;
/// A longer line prefix yields no column rather than an unbounded read. `GetText` bounds the
/// value in UTF-16 units; treating the count as characters only makes the bound stricter.
const MAX_CARET_COLUMN_CHARS: usize = 65_536;
/// A longer text before the caret yields no line number rather than reading the whole buffer.
/// Bounded in UTF-16 units like the column.
const MAX_CARET_DOCUMENT_CHARS: usize = 1_048_576;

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
    SelectedText {
        /// Only accept the focused element when it belongs to this process.
        pid: Option<u32>,
        reply: Sender<Result<Option<String>>>,
    },
    BrowserUrl {
        window: isize,
        reply: Sender<Result<Option<String>>>,
    },
    UiTree {
        request: UiTreeRequest,
        window: isize,
        reply: Sender<Result<UiNode>>,
    },
    PopupTree {
        request: PopupTreeRequest,
        /// The bound window the menu was opened from.
        window: isize,
        reply: Sender<Result<PopupTree>>,
    },
    TextCaret {
        request: CaretRequest,
        /// The window the policy check resolved; the focused element must still sit inside it.
        window: isize,
        reply: Sender<Result<Option<TextCaret>>>,
    },
    DocumentText {
        request: DocumentTextRequest,
        /// The window the policy check resolved; the focused element must still sit inside it.
        window: isize,
        reply: Sender<Result<Option<DocumentText>>>,
    },
    ElementAt {
        point: POINT,
        /// Only accept the element when it belongs to this process.
        pid: u32,
        /// The clicked event's top-level window: helper-process content inside it (WebView2, CEF)
        /// is accepted even though its elements report the helper's pid.
        window: isize,
        reply: Sender<Result<Option<String>>>,
    },
    NodeAction {
        reference: NodeRef,
        /// The app the snapshot was read under; the window must still belong to it.
        pid: u32,
        /// The window the snapshot was bound to.
        window: isize,
        action: NodeAction,
        /// The bounds the snapshot was read with, so the walk visits the same nodes.
        max_depth: u32,
        max_nodes: u32,
        /// The state a background action was decided from; `None` for an inline action.
        expected: Option<NodeExpectation>,
        reply: Sender<Result<NodeActionResult>>,
        /// Sent only after `reply`, so a slow observation can never delay or fail the action.
        observation_reply: Sender<NodeObservation>,
    },
}

impl Uia {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn selected_text(&self, pid: Option<u32>) -> Result<Option<String>> {
        self.request(
            |reply| Request::SelectedText { pid, reply },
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

    pub(crate) fn ui_tree(&self, request: UiTreeRequest, window: isize) -> Result<UiNode> {
        self.request(
            |reply| Request::UiTree {
                request,
                window,
                reply,
            },
            UI_TREE_TIMEOUT,
            "ui_tree",
        )
    }

    /// Finds the menu window `window` just opened and reads it as its own tree. The lookup is
    /// bounded by [`PopupTreeRequest::wait`]; the tree walk uses the same limits as `ui_tree`.
    pub(crate) fn popup_tree(&self, request: PopupTreeRequest, window: isize) -> Result<PopupTree> {
        self.request(
            |reply| Request::PopupTree {
                request,
                window,
                reply,
            },
            POPUP_TREE_TIMEOUT,
            "popup_tree",
        )
    }

    pub(crate) fn text_caret(
        &self,
        request: CaretRequest,
        window: isize,
    ) -> Result<Option<TextCaret>> {
        self.request(
            |reply| Request::TextCaret {
                request,
                window,
                reply,
            },
            CARET_TIMEOUT,
            "text_caret",
        )
    }

    /// The focused document's selection and bounded document text, through the accessibility text
    /// pattern. Nothing is focused, typed, scrolled or copied (#562).
    pub(crate) fn document_text(
        &self,
        request: DocumentTextRequest,
        window: isize,
    ) -> Result<Option<DocumentText>> {
        self.request(
            |reply| Request::DocumentText {
                request,
                window,
                reply,
            },
            BROWSER_TEXT_TIMEOUT,
            "document_text",
        )
    }

    /// A short label for the element at a physical screen point (`Button "Next"`), for a click,
    /// but only when the element belongs to `pid`, or sits inside `window`, the click's
    /// top-level window, when its process is a helper's. `Ok(None)` when nothing is there, the
    /// point is outside every window, or the window under it is no longer the click's app: the
    /// hit-test runs after the click, and the point may now be covered by another app (#164).
    pub(crate) fn element_from_point(
        &self,
        point: POINT,
        pid: u32,
        window: isize,
    ) -> Result<Option<String>> {
        self.request(
            |reply| Request::ElementAt {
                point,
                pid,
                window,
                reply,
            },
            ELEMENT_AT_TIMEOUT,
            "element_from_point",
        )
    }

    /// One quiet action on a node from the current snapshot: find the element by the stable
    /// identity the snapshot emitted inside the bound window, then activate it through its
    /// pattern. Never focuses, moves the pointer, clicks or writes the clipboard.
    ///
    /// The action's result is awaited separately from the observation that follows it: once the
    /// worker reports the result, a slow or wedged observation read can only time out its own
    /// short wait and leave the observation unknown, never turn the action into an error.
    #[allow(clippy::too_many_arguments)] // the caller already holds the request's fields
    pub(crate) fn act_on_node(
        &self,
        reference: NodeRef,
        pid: u32,
        window: isize,
        action: NodeAction,
        max_depth: u32,
        max_nodes: u32,
        expected: Option<NodeExpectation>,
    ) -> Result<NodeActionResult> {
        let _gate = lock(&self.gate);
        let worker = self
            .worker()
            .map_err(|message| os("act_on_node", message))?;
        let (reply_tx, reply_rx) = mpsc::channel();
        let (observation_tx, observation_rx) = mpsc::channel();
        let request = Request::NodeAction {
            reference,
            pid,
            window,
            action,
            max_depth,
            max_nodes,
            expected,
            reply: reply_tx,
            observation_reply: observation_tx,
        };
        if worker.send(request).is_err() {
            self.reset();
            return Err(os(
                "act_on_node",
                "the UI Automation worker is not running".into(),
            ));
        }
        let mut result = match reply_rx.recv_timeout(NODE_ACTION_TIMEOUT) {
            Ok(result) => result?,
            Err(_) => {
                self.reset();
                return Err(os("act_on_node", "UI Automation did not answer".into()));
            }
        };
        // The outcome above is final; the observation is best-effort and its failure cannot
        // change `dispatched`. A value write receives its re-read value from here, so a missed
        // observation leaves it unknown and the write unverified rather than failing it.
        match observation_rx.recv_timeout(NODE_OBSERVATION_TIMEOUT) {
            Ok(observation) => {
                if let Some(value) = &observation.value {
                    result.observed_value = Some(value.clone());
                    result.state.value = Some(value.clone());
                }
                if observation.selected.is_some() {
                    result.state.selected = observation.selected;
                }
                if observation.expanded.is_some() {
                    result.state.expanded = observation.expanded;
                }
                if observation.toggled.is_some() {
                    result.state.toggled = observation.toggled;
                }
                result.observation = observation;
            }
            // A live worker is only slow, not wedged: the wait is far shorter than the provider's
            // own timeouts, so keep it for the next request. A worker that never returns is
            // reclaimed by that request's timeout, as for any other provider call.
            Err(RecvTimeoutError::Timeout) => {}
            // The worker is gone, so its sender must not stay in the slot.
            Err(RecvTimeoutError::Disconnected) => self.reset(),
        }
        Ok(result)
    }

    fn request<T: Send + 'static>(
        &self,
        make: impl FnOnce(Sender<Result<T>>) -> Request,
        timeout: Duration,
        operation: &'static str,
    ) -> Result<T> {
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
        Request::SelectedText { pid, reply } => {
            // A panic must not unwind through the worker loop or kill later captures.
            let result = catch_unwind(AssertUnwindSafe(|| selected_text(automation, pid)))
                .unwrap_or_else(|_| Err(os("selected_text", "UI Automation panicked".into())));
            let _ = reply.send(result);
        }
        Request::BrowserUrl { window, reply } => {
            let result = catch_unwind(AssertUnwindSafe(|| browser_url(automation, window)))
                .unwrap_or_else(|_| Err(os("browser_url", "UI Automation panicked".into())));
            let _ = reply.send(result);
        }
        Request::UiTree {
            request,
            window,
            reply,
        } => {
            let result = catch_unwind(AssertUnwindSafe(|| ui_tree(automation, request, window)))
                .unwrap_or_else(|_| Err(os("ui_tree", "UI Automation panicked".into())));
            let _ = reply.send(result);
        }
        Request::PopupTree {
            request,
            window,
            reply,
        } => {
            let result = catch_unwind(AssertUnwindSafe(|| popup_tree(automation, request, window)))
                .unwrap_or_else(|_| Err(os("popup_tree", "UI Automation panicked".into())));
            let _ = reply.send(result);
        }
        Request::TextCaret {
            request,
            window,
            reply,
        } => {
            let result = catch_unwind(AssertUnwindSafe(|| text_caret(automation, request, window)))
                .unwrap_or_else(|_| Err(os("text_caret", "UI Automation panicked".into())));
            let _ = reply.send(result);
        }
        Request::DocumentText {
            request,
            window,
            reply,
        } => {
            let result = catch_unwind(AssertUnwindSafe(|| {
                document_text(automation, &request, window)
            }))
            .unwrap_or_else(|_| Err(os("document_text", "UI Automation panicked".into())));
            let _ = reply.send(result);
        }
        Request::ElementAt {
            point,
            pid,
            window,
            reply,
        } => {
            let result = catch_unwind(AssertUnwindSafe(|| {
                element_at(automation, point, pid, window)
            }))
            .unwrap_or_else(|_| Err(os("element_from_point", "UI Automation panicked".into())));
            let _ = reply.send(result);
        }
        Request::NodeAction {
            reference,
            pid,
            window,
            action,
            max_depth,
            max_nodes,
            expected,
            reply,
            observation_reply,
        } => {
            let acted = catch_unwind(AssertUnwindSafe(|| {
                node_action(
                    automation,
                    &reference,
                    pid,
                    window,
                    &action,
                    max_depth,
                    max_nodes,
                    expected.as_ref(),
                )
            }))
            .unwrap_or_else(|_| Err(os("act_on_node", "UI Automation panicked".into())));
            match acted {
                Ok(acted) => {
                    let Acted {
                        result,
                        element,
                        window,
                        value_pattern,
                    } = acted;
                    let _ = reply.send(Ok(result));
                    // Everything above is settled; a slow observation loses only facets. The
                    // deadline keeps a slow provider from holding the worker for the caller's
                    // next request: each remaining read is skipped once the budget is spent.
                    let deadline = Instant::now() + NODE_OBSERVATION_TIMEOUT;
                    let observation = catch_unwind(AssertUnwindSafe(|| {
                        observe_target(&element, window, &action, value_pattern.as_ref(), deadline)
                    }))
                    .unwrap_or_default();
                    let _ = observation_reply.send(observation);
                }
                Err(error) => {
                    let _ = reply.send(Err(error));
                }
            }
        }
    }
}

/// The element under a physical screen point, as a short label, when it belongs to `pid` or sits
/// inside `window`, the click's top-level window. An element of another app is `Ok(None)` before
/// any of its properties are read; an unavailable element is `Ok(None)`; any other failure is an
/// error, which the input worker ignores (the click still counts, it just cannot be named).
fn element_at(
    automation: &IUIAutomation,
    point: POINT,
    pid: u32,
    window: isize,
) -> Result<Option<String>> {
    // SAFETY: a hit-test on a live client; it reads geometry and does not change focus.
    let element = match unsafe { automation.ElementFromPoint(point) } {
        Ok(element) => element,
        Err(error)
            if error.code().0 as u32
                == windows::Win32::UI::Accessibility::UIA_E_ELEMENTNOTAVAILABLE =>
        {
            return Ok(None);
        }
        Err(error) => {
            return Err(os(
                "element_from_point",
                format!("ElementFromPoint failed: {error}"),
            ));
        }
    };
    // The click's window is known from when it happened; the point now points at whatever is on
    // top. Reading a name from another app here would put an excluded app's text into the event.
    if !belongs_to(&element, pid) && !inside_window(automation, &element, window) {
        return Ok(None);
    }
    let role = unsafe { element.CurrentControlType() }
        .ok()
        .map(|control_type| classify(control_type.0).1)
        .filter(|role| !role.is_empty());
    // A password field's name must not be recorded, even if a provider exposes one.
    let name = if is_password(&element) {
        String::new()
    } else {
        property(unsafe { element.CurrentName() })
    };
    Ok(element_label(role, name))
}

/// `Role "Name"`, one of the two, or nothing. Names come from another app, so they are clipped.
fn element_label(role: Option<String>, name: String) -> Option<String> {
    let name = non_empty(name.trim().to_owned()).map(|name| clip(&name, 80));
    match (role, name) {
        (Some(role), Some(name)) => Some(format!("{role} \"{name}\"")),
        (Some(role), None) => Some(role),
        (None, Some(name)) => Some(format!("\"{name}\"")),
        (None, None) => None,
    }
}

fn clip(text: &str, max_chars: usize) -> String {
    let mut out: String = text.chars().take(max_chars).collect();
    if text.chars().count() > max_chars {
        out.push('…');
    }
    out
}

fn selected_text(automation: &IUIAutomation, pid: Option<u32>) -> Result<Option<String>> {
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

    // The caller checked an app before reading; the element in front now must be that app's.
    // Otherwise focus moved while the capture ran and the selection belongs to another app.
    if let Some(pid) = pid
        && !belongs_to(&focused, pid)
    {
        return Ok(None);
    }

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

/// The captured browser window's document: its selection and bounded document text. The document
/// is found inside the captured window rather than from the system-wide focused element, so the
/// read still returns the page while Tweakie's own panel holds focus and so an address bar or a
/// page input is never returned as the page. A password field with keyboard focus inside the
/// captured window refuses the read, as before: nothing is returned from that window. Only reads
/// run; focus, scroll and selection are untouched.
fn document_text(
    automation: &IUIAutomation,
    request: &DocumentTextRequest,
    window: isize,
) -> Result<Option<DocumentText>> {
    let max_chars = (request.max_chars as usize).clamp(1, MAX_BROWSER_DOCUMENT_CHARS);
    if focused_password(automation, request.expected_pid, window) {
        return Ok(Some(password_text()));
    }
    let window = HWND(window as *mut core::ffi::c_void);
    // SAFETY: opens the captured window's element from a live client; no state is changed.
    let root = unsafe { automation.ElementFromHandle(window) }.map_err(|error| {
        os(
            "document_text",
            format!("could not open the browser window: {error}"),
        )
    })?;
    // A document control may be the window itself (a PDF viewer window), then the page lives below
    // it. Chromium exposes the active page as a Document; a provider that only offers TextPattern2
    // is tried second.
    let root_is_document = unsafe { root.CurrentControlType() }
        .is_ok_and(|control| control.0 == UIA_DocumentControlTypeId.0);
    if root_is_document && let Some(result) = element_text(&root, max_chars, request.from_end) {
        return result.map(Some);
    }
    // When the captured window holds keyboard focus, the focused document is the page the user is
    // on, even if its provider reports it off screen while another window covers the browser.
    if let Some(document) = focused_document(automation, window.0 as isize)
        && let Some(result) = element_text(&document, max_chars, request.from_end)
    {
        return result.map(Some);
    }
    // SAFETY: opens a property condition and searches the window; nothing is changed.
    let condition = unsafe {
        automation.CreatePropertyCondition(
            UIA_ControlTypePropertyId,
            &VARIANT::from(UIA_DocumentControlTypeId.0),
        )
    }
    .map_err(|error| {
        os(
            "document_text",
            format!("could not build a UIA condition: {error}"),
        )
    })?;
    let documents =
        unsafe { root.FindAll(TreeScope_Descendants, &condition) }.map_err(|error| {
            os(
                "document_text",
                format!("could not search the browser window: {error}"),
            )
        })?;
    let total = unsafe { documents.Length() }.unwrap_or(0);
    let window_rect = unsafe { root.CurrentBoundingRectangle() }.ok().map(rect);
    // A window can expose several documents (one per open tab, docked developer tools, a side
    // panel). Rank the visible ones by how much of the window they cover, so the page wins over a
    // smaller panel, and never fall back to an off-screen document: an inactive tab's text must
    // not be returned as the captured page. A single document is read even when its provider calls
    // it off screen — there is no other page to confuse it with. Every document is ranked, so a
    // long tab strip cannot hide the active page past the text-read budget below.
    let mut candidates = Vec::new();
    for index in 0..total {
        let Ok(element) = (unsafe { documents.GetElement(index) }) else {
            continue;
        };
        let offscreen = unsafe { element.CurrentIsOffscreen() }.is_ok_and(|value| value.as_bool());
        if offscreen && total > 1 {
            continue;
        }
        let area = window_rect
            .and_then(|window_rect| {
                unsafe { element.CurrentBoundingRectangle() }
                    .ok()
                    .map(|bounds| visible_area(rect(bounds), window_rect))
            })
            .unwrap_or(0);
        candidates.push((area, element));
    }
    candidates.sort_by_key(|(area, _)| std::cmp::Reverse(*area));
    for (_, element) in candidates.into_iter().take(MAX_BROWSER_DOCUMENTS) {
        if let Some(result) = element_text(&element, max_chars, request.from_end) {
            return result.map(Some);
        }
    }
    Ok(Some(no_text()))
}

/// The Document that holds keyboard focus inside the captured window, if any. Walking up from the
/// focused element keeps the address bar, the page's own inputs and another window's focus out of
/// the answer: only a document ancestor of the focus is returned.
fn focused_document(automation: &IUIAutomation, window: isize) -> Option<IUIAutomationElement> {
    // SAFETY: reads the focused element from a live client; no state is changed.
    let Ok(focused) = (unsafe { automation.GetFocusedElement() }) else {
        return None;
    };
    if !inside_window(automation, &focused, window) {
        return None;
    }
    // SAFETY: a live client; the walker is owned by it.
    let Ok(walker) = (unsafe { automation.ControlViewWalker() }) else {
        return None;
    };
    let mut current = focused;
    for _ in 0..MAX_OWNER_WALK {
        // SAFETY: reads a property of a live element; no state is changed.
        if unsafe { current.CurrentControlType() }
            .is_ok_and(|control| control.0 == UIA_DocumentControlTypeId.0)
        {
            return Some(current);
        }
        // SAFETY: a live element and walker; an unavailable parent is an error, not a crash.
        match unsafe { walker.GetParentElement(&current) } {
            Ok(parent) => current = parent,
            Err(_) => return None,
        }
    }
    None
}

/// The area two rectangles share, zero when they do not overlap.
fn visible_area(control: browser::Rect, window: browser::Rect) -> i64 {
    let width = control.right.min(window.right) - control.left.max(window.left);
    let height = control.bottom.min(window.bottom) - control.top.max(window.top);
    if width <= 0 || height <= 0 {
        0
    } else {
        i64::from(width) * i64::from(height)
    }
}

/// Reads an element through its text pattern, preferring the first and falling back to the second;
/// a provider may expose only one of the two. `None` when the element has no text pattern.
fn element_text(
    element: &IUIAutomationElement,
    max_chars: usize,
    from_end: bool,
) -> Option<Result<DocumentText>> {
    // SAFETY: pattern lookups on a live element; no state is changed.
    if let Ok(pattern) =
        unsafe { element.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId) }
    {
        return Some(pattern_read(&pattern, max_chars, from_end));
    }
    // SAFETY: the same lookup with the second text pattern id.
    if let Ok(pattern) =
        unsafe { element.GetCurrentPatternAs::<IUIAutomationTextPattern2>(UIA_TextPattern2Id) }
    {
        return Some(pattern_read(&pattern, max_chars, from_end));
    }
    None
}

fn no_text() -> DocumentText {
    DocumentText {
        mode: DocumentTextMode::NoPattern,
        selection: None,
        selection_truncated: false,
        document: None,
        document_truncated: false,
        document_from_end: false,
    }
}

fn password_text() -> DocumentText {
    DocumentText {
        mode: DocumentTextMode::Password,
        selection: None,
        selection_truncated: false,
        document: None,
        document_truncated: false,
        document_from_end: false,
    }
}

/// Whether the keyboard focus is a password field inside the captured window. Focus elsewhere (the
/// panel, another app) does not refuse the read; an unreadable focused element only loses this
/// check, never fabricates a password.
fn focused_password(automation: &IUIAutomation, pid: u32, window: isize) -> bool {
    // SAFETY: reads the focused element from a live client; no state is changed.
    let Ok(focused) = (unsafe { automation.GetFocusedElement() }) else {
        return false;
    };
    (belongs_to(&focused, pid) || inside_window(automation, &focused, window))
        && is_password(&focused)
}

fn pattern_read(
    pattern: &IUIAutomationTextPattern,
    max_chars: usize,
    from_end: bool,
) -> Result<DocumentText> {
    let (selection, selection_truncated) = text_selection_bounded(pattern, max_chars);
    let (document, document_truncated, document_from_end) =
        text_document(pattern, max_chars, from_end);
    Ok(DocumentText {
        mode: DocumentTextMode::Text,
        selection,
        selection_truncated,
        document,
        document_truncated,
        document_from_end,
    })
}

/// The selected ranges joined up to `max_chars` characters, and whether the selection continued
/// past that bound. The ranges are trimmed and joined with newlines, as the shared selection read
/// does, but bounded by characters for the content reader rather than by the shared read's byte
/// budget.
fn text_selection_bounded(
    pattern: &IUIAutomationTextPattern,
    max_chars: usize,
) -> (Option<String>, bool) {
    // SAFETY: reads the selection from a live pattern; no copy or focus is triggered.
    let Ok(ranges) = (unsafe { pattern.GetSelection() }) else {
        return (None, false);
    };
    let Ok(count) = (unsafe { ranges.Length() }) else {
        return (None, false);
    };
    let ask = ask_units(max_chars);
    let mut text = String::new();
    let mut taken = 0usize;
    let mut truncated = false;
    for index in 0..count {
        let Ok(range) = (unsafe { ranges.GetElement(index) }) else {
            continue;
        };
        let Ok(value) = (unsafe { range.GetText(ask) }) else {
            continue;
        };
        let part = value.to_string();
        if part.trim().is_empty() {
            continue;
        }
        if !text.is_empty() {
            if taken >= max_chars {
                truncated = true;
                break;
            }
            text.push('\n');
            taken += 1;
        }
        for character in part.chars() {
            if taken >= max_chars {
                truncated = true;
                break;
            }
            text.push(character);
            taken += 1;
        }
        if truncated {
            break;
        }
    }
    ((!text.trim().is_empty()).then_some(text), truncated)
}

/// The document window, up to `max_chars`: its prefix, or its suffix when `from_end` is set and
/// the provider can move a range. Returns whether more text lies beyond the window and whether
/// the window is the document's end. A provider that cannot produce a tail falls back to the
/// prefix and reports that, so the caller never labels a head window as the newest text.
fn text_document(
    pattern: &IUIAutomationTextPattern,
    max_chars: usize,
    from_end: bool,
) -> (Option<String>, bool, bool) {
    // SAFETY: reads a range of a live pattern; focus, scroll and selection are untouched.
    let Ok(range) = (unsafe { pattern.DocumentRange() }) else {
        return (None, false, false);
    };
    if from_end && let Some((text, truncated)) = text_document_tail(&range, max_chars) {
        return (Some(text), truncated, true);
    }
    let Ok(text) = (unsafe { range.GetText(ask_units(max_chars)) }) else {
        return (None, false, false);
    };
    let (out, truncated) = bounded_prefix(&text.to_string(), max_chars);
    (Some(out), truncated, false)
}

/// The document's last `max_chars` characters, and whether text remains before them. `None`
/// when the provider fails to move a cloned range, so the caller can read the head instead of
/// reporting an empty or wrong tail.
fn text_document_tail(range: &IUIAutomationTextRange, max_chars: usize) -> Option<(String, bool)> {
    let tail = clone_range(range)?;
    // SAFETY: shrinks a private copy of the document range to end at the document end.
    if unsafe {
        tail.MoveEndpointByRange(
            TextPatternRangeEndpoint_Start,
            range,
            TextPatternRangeEndpoint_End,
        )
    }
    .is_err()
    {
        return None;
    }
    let ask = i32::try_from(max_chars).unwrap_or(i32::MAX);
    // Walk the start back toward the document start; a shorter document stops at that start. A
    // provider that reports success without moving leaves the range collapsed at the end: there
    // is no tail to return, and the caller must read the head instead of an empty document.
    // SAFETY: moves an endpoint of the private range; no state is changed.
    let moved = unsafe {
        tail.MoveEndpointByUnit(TextPatternRangeEndpoint_Start, TextUnit_Character, -ask)
    }
    .ok()?;
    if moved <= 0 {
        return None;
    }
    // SAFETY: reads text from the private range; the fetch is capped.
    let Ok(text) = (unsafe { tail.GetText(ask_units(max_chars)) }) else {
        return None;
    };
    let (out, cut) = bounded_prefix(&text.to_string(), max_chars);
    // A whitespace-only tail says nothing; the token-bearing text is before it, so the head read
    // is the honest window.
    if out.trim().is_empty() {
        return None;
    }
    // A start past the document start means earlier text was left out. An unreadable comparison
    // cannot prove the window reaches the document start, so it is reported as truncated.
    let truncated = cut
        || match unsafe {
            tail.CompareEndpoints(
                TextPatternRangeEndpoint_Start,
                range,
                TextPatternRangeEndpoint_Start,
            )
        } {
            Ok(order) => order != 0,
            Err(_) => true,
        };
    Some((out, truncated))
}

/// `GetText` counts UTF-16 units, not characters. Ask for enough units to hold `max_chars + 1`
/// non-BMP characters so a cut is visible in the characters counted below; otherwise an astral
/// character would hide the cut and the prefix would be reported as complete.
fn ask_units(max_chars: usize) -> i32 {
    max_chars
        .saturating_mul(2)
        .saturating_add(2)
        .min(i32::MAX as usize - 1) as i32
}

/// The first `max_chars` characters of `text`, and whether more characters followed.
fn bounded_prefix(text: &str, max_chars: usize) -> (String, bool) {
    let mut out = String::new();
    for (taken, character) in text.chars().enumerate() {
        if taken >= max_chars {
            return (out, true);
        }
        out.push(character);
    }
    (out, false)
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

// ---- text caret ------------------------------------------------------------------------

/// The focused text control's caret line, column and line window. UI Automation is only queried:
/// focus, selection, scroll position and the clipboard are never changed, and every range
/// operation below runs on a clone, never on the live selection.
fn text_caret(
    automation: &IUIAutomation,
    request: CaretRequest,
    window: isize,
) -> Result<Option<TextCaret>> {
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
                "text_caret",
                format!("GetFocusedElement failed: {error}"),
            ));
        }
    };

    // The caller checked one app and window before reading; the element in front now must still
    // be that app's and inside that window. Focus can move while the request waits for the
    // worker, including to another field in the same process (a find/replace dialog).
    let Some(pid) = request.expected_pid else {
        return Ok(None);
    };
    if !belongs_to(&focused, pid) || !inside_window(automation, &focused, window) {
        return Ok(None);
    }
    // A password field's caret and line are never read, even if a provider offers TextPattern.
    if is_password(&focused) || !is_text_editor(&focused) {
        return Ok(None);
    }

    // TextPattern2 reports the active caret directly. A provider with only TextPattern usually
    // reports the insertion point as its selection, so a collapsed first selection is the
    // fallback. A non-collapsed selection names no active end, so it is never treated as a caret.
    // SAFETY: pattern lookups on a live element; a provider may expose only one of the two.
    if let Ok(pattern) =
        unsafe { focused.GetCurrentPatternAs::<IUIAutomationTextPattern2>(UIA_TextPattern2Id) }
    {
        let mut active = BOOL(0);
        // SAFETY: reads the caret of a live pattern; no state is changed.
        if let Ok(caret) = unsafe { pattern.GetCaretRange(&mut active) }
            && active.as_bool()
        {
            return caret_from(&pattern, &caret, request.max_line_chars);
        }
        if let Some(caret) = first_selection(&pattern) {
            return caret_from(&pattern, &caret, request.max_line_chars);
        }
        return Ok(None);
    }
    if let Ok(pattern) =
        unsafe { focused.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId) }
        && let Some(caret) = first_selection(&pattern)
    {
        return caret_from(&pattern, &caret, request.max_line_chars);
    }
    Ok(None)
}

/// Whether the focused element is a document text control rather than another field in the same
/// window. Dialog fields also expose TextPattern, but their caret belongs to a search, replace or
/// line-number box, not the document; Notepad names them in their automation id or name. This is
/// a bounded heuristic, not a proof of which control is the document.
fn is_text_editor(element: &IUIAutomationElement) -> bool {
    // SAFETY: reads properties of a live element; no state is changed.
    let control_type = unsafe { element.CurrentControlType() }
        .ok()
        .map(|kind| kind.0);
    let text_control = matches!(control_type, Some(id)
        if id == UIA_DocumentControlTypeId.0 || id == UIA_EditControlTypeId.0);
    if !text_control {
        return false;
    }
    let automation_id = property(unsafe { element.CurrentAutomationId() });
    let name = property(unsafe { element.CurrentName() });
    !is_dialog_field(&automation_id, &name)
}

/// Whether an edit control's id or name marks it as a find/replace/go-to field. Notepad's
/// dialogs and flyouts are in the same process as the document, so a pid check cannot exclude
/// them; the field's own identity has to. A word list is a heuristic: a localized provider that
/// names the field something else is still treated as the document.
fn is_dialog_field(automation_id: &str, name: &str) -> bool {
    let automation_id = automation_id.to_ascii_lowercase();
    if [
        "search",
        "find",
        "replace",
        "goto",
        "linenumber",
        "line number",
    ]
    .iter()
    .any(|word| automation_id.contains(word))
    {
        return true;
    }
    let name = name.trim().to_ascii_lowercase();
    matches!(
        name.as_str(),
        "find"
            | "search"
            | "find what"
            | "replace"
            | "replace with"
            | "go to line"
            | "line number"
            | "查找"
            | "搜索"
            | "查找内容"
            | "替换"
            | "替换为"
            | "转到行"
            | "行号"
    )
}

/// The first selected range, only when it is a collapsed insertion point. When nothing is
/// selected, text providers report a collapsed range at the insertion point, which is the caret a
/// TextPattern-only provider can offer. A selected range holds text, and UI Automation does not
/// say which end is the active caret, so its start is not a safe substitute.
fn first_selection(pattern: &IUIAutomationTextPattern) -> Option<IUIAutomationTextRange> {
    // SAFETY: reads the selection from a live pattern; no copy or focus is triggered.
    let ranges = unsafe { pattern.GetSelection() }.ok()?;
    // SAFETY: reads the count and one element from a live range array.
    let count = unsafe { ranges.Length() }.ok()?;
    if count <= 0 {
        return None;
    }
    let range = unsafe { ranges.GetElement(0) }.ok()?;
    is_collapsed(&range).then_some(range)
}

/// Whether a text range is empty, so its start and end are the same insertion point.
fn is_collapsed(range: &IUIAutomationTextRange) -> bool {
    // SAFETY: compares two endpoints of a live range; no state is changed.
    let order = unsafe {
        range.CompareEndpoints(
            TextPatternRangeEndpoint_Start,
            range,
            TextPatternRangeEndpoint_End,
        )
    };
    order == Ok(0)
}

/// An independent UIA range. The Rust `Clone` trait on a COM interface only AddRefs the same
/// object, so mutating that alias with `ExpandToEnclosingUnit` or `MoveEndpointByRange` would
/// move the source range too; UIA's own `Clone` method returns a separate range.
fn clone_range(range: &IUIAutomationTextRange) -> Option<IUIAutomationTextRange> {
    // SAFETY: calls UIA's Clone method on a live range; no state is changed.
    unsafe { range.Clone() }.ok()
}

/// Whether a UIA `GetText(max + 1)` result may be truncated. UIA bounds the value in UTF-16
/// units, so a byte- or scalar-count comparison could accept a truncated astral-character prefix
/// as complete. A result at or below the cap was read whole.
fn beyond_unit_cap(text: &str, cap: usize) -> bool {
    text.encode_utf16().count() > cap
}

/// Compute the caret's line, column and line window from cloned ranges. A field the provider
/// fails to read is listed in [`TextCaret::unread`]; a field omitted because its bounded read hit
/// a cap is not, so the caller can tell a failure from a size limit.
fn caret_from(
    pattern: &IUIAutomationTextPattern,
    caret: &IUIAutomationTextRange,
    requested: u32,
) -> Result<Option<TextCaret>> {
    let max_line = usize::try_from(requested)
        .unwrap_or(MAX_CARET_LINE_CHARS)
        .clamp(1, MAX_CARET_LINE_CHARS);
    let mut unread = Vec::new();
    let (line_text, truncated, column) = match clone_range(caret) {
        // SAFETY: expands an independent range to its line; the caret and the user's selection
        // are unchanged.
        Some(line_range) if unsafe { line_range.ExpandToEnclosingUnit(TextUnit_Line) }.is_ok() => {
            // A provider counts `maxLength` in UTF-16 units, and an astral character costs two
            // of them, so fetch twice the character cap plus slack before deciding whether the
            // line is longer. SAFETY: reads text from a live range; the fetch is capped below.
            let fetch = max_line.saturating_mul(2).saturating_add(CARET_TEXT_SLACK);
            let (line_text, truncated) =
                match unsafe { line_range.GetText(i32::try_from(fetch).unwrap_or(i32::MAX)) } {
                    Ok(text) => line_window(&text.to_string(), max_line),
                    Err(_) => {
                        unread.push(CaretField::LineText);
                        (None, false)
                    }
                };
            let column = caret_column(&line_range, caret, &mut unread);
            (line_text, truncated, column)
        }
        _ => {
            unread.push(CaretField::LineText);
            unread.push(CaretField::Column);
            (None, false, None)
        }
    };
    let line = caret_line(pattern, caret, &mut unread);
    Ok(Some(TextCaret {
        line,
        column,
        line_text,
        truncated,
        unread,
    }))
}

/// The caret's column, from the cloned line start to the caret start. A prefix beyond the cap
/// reports no column instead of an unbounded read; a provider failure is recorded as unread.
fn caret_column(
    line: &IUIAutomationTextRange,
    caret: &IUIAutomationTextRange,
    unread: &mut Vec<CaretField>,
) -> Option<u32> {
    let Some(prefix) = clone_range(line) else {
        unread.push(CaretField::Column);
        return None;
    };
    // SAFETY: shrinks an independent range; the line, caret and user's selection are unchanged.
    if unsafe {
        prefix.MoveEndpointByRange(
            TextPatternRangeEndpoint_End,
            caret,
            TextPatternRangeEndpoint_Start,
        )
    }
    .is_err()
    {
        unread.push(CaretField::Column);
        return None;
    }
    // SAFETY: reads text from a live range; the fetch is capped.
    let Ok(text) =
        (unsafe { prefix.GetText(i32::try_from(MAX_CARET_COLUMN_CHARS + 1).unwrap_or(i32::MAX)) })
    else {
        unread.push(CaretField::Column);
        return None;
    };
    let text = text.to_string();
    if beyond_unit_cap(&text, MAX_CARET_COLUMN_CHARS) {
        return None;
    }
    u32::try_from(text.chars().count() + 1).ok()
}

/// The caret's line number, from the document start to the caret start. A prefix beyond the cap
/// reports no line rather than reading the whole buffer; a provider failure is recorded as unread.
fn caret_line(
    pattern: &IUIAutomationTextPattern,
    caret: &IUIAutomationTextRange,
    unread: &mut Vec<CaretField>,
) -> Option<u32> {
    // SAFETY: reads the document range from a live pattern; no state is changed.
    let Ok(before) = (unsafe { pattern.DocumentRange() }) else {
        unread.push(CaretField::Line);
        return None;
    };
    // SAFETY: shrinks a private copy of the document range to end at the caret.
    if unsafe {
        before.MoveEndpointByRange(
            TextPatternRangeEndpoint_End,
            caret,
            TextPatternRangeEndpoint_Start,
        )
    }
    .is_err()
    {
        unread.push(CaretField::Line);
        return None;
    }
    // SAFETY: reads text from a live range; the fetch is capped.
    let Ok(text) = (unsafe {
        before.GetText(i32::try_from(MAX_CARET_DOCUMENT_CHARS + 1).unwrap_or(i32::MAX))
    }) else {
        unread.push(CaretField::Line);
        return None;
    };
    let text = text.to_string();
    if beyond_unit_cap(&text, MAX_CARET_DOCUMENT_CHARS) {
        return None;
    }
    Some(line_number(&text))
}

/// The current line without its terminator, capped at `max_chars`, and whether it was longer.
fn line_window(text: &str, max_chars: usize) -> (Option<String>, bool) {
    let text = text.trim_end_matches(['\r', '\n']);
    let mut chars = text.chars();
    let window: String = chars.by_ref().take(max_chars).collect();
    let truncated = chars.next().is_some();
    ((!window.is_empty()).then_some(window), truncated)
}

/// A 1-based line number counted from the text before the caret. Both CRLF and a lone CR or LF
/// are one line break, so the number does not depend on the provider's terminator style.
fn line_number(text: &str) -> u32 {
    let mut line = 1u32;
    let mut chars = text.chars().peekable();
    while let Some(character) = chars.next() {
        match character {
            '\n' => line = line.saturating_add(1),
            '\r' => {
                line = line.saturating_add(1);
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
            }
            _ => {}
        }
    }
    line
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

// ---- quiet node actions (P6) -----------------------------------------------------------

fn expired(operation: &'static str, message: &str) -> DriverError {
    DriverError::Expired {
        operation,
        message: message.into(),
    }
}

/// What locating the referenced node found.
enum Located {
    One(IUIAutomationElement),
    None,
    /// The bounded walk ran out of nodes or time before covering the window.
    Truncated,
}

/// One quiet action on a node of the snapshot's window. The node is located by the identity the
/// snapshot emitted, never by position; a positional fallback identity, a node that disappeared,
/// a disabled/offscreen/password node or a missing pattern is refused. The action itself goes
/// through the platform pattern, so it does not focus the control or touch the pointer.
#[allow(clippy::too_many_arguments)] // the worker request already carries these fields
fn node_action(
    automation: &IUIAutomation,
    reference: &NodeRef,
    pid: u32,
    window: isize,
    action: &NodeAction,
    max_depth: u32,
    max_nodes: u32,
    expected: Option<&NodeExpectation>,
) -> Result<Acted> {
    let window = HWND(window as *mut _);
    if window.is_invalid() {
        return Err(expired(
            "act_on_node",
            "the window the snapshot was read under is gone",
        ));
    }
    // SAFETY: reads the bound window's element from a live client.
    let root = unsafe { automation.ElementFromHandle(window) }.map_err(|error| {
        os(
            "act_on_node",
            format!("could not open the bound window: {error}"),
        )
    })?;
    // SAFETY: reads the element's process id; no state is changed.
    let owner = unsafe { root.CurrentProcessId() }
        .ok()
        .and_then(|owner| u32::try_from(owner).ok());
    if owner != Some(pid) {
        return Err(expired(
            "act_on_node",
            "the window now belongs to another process",
        ));
    }
    // SAFETY: builds the control-view condition on a live client.
    let condition = unsafe { automation.ControlViewCondition() }.map_err(|error| {
        os(
            "act_on_node",
            format!("could not build the control view: {error}"),
        )
    })?;
    let (max_depth, max_nodes) = (
        max_depth.min(MAX_TREE_DEPTH),
        max_nodes.clamp(1, MAX_TREE_NODES),
    );
    let element = match locate(&root, &condition, &reference.node.0, max_depth, max_nodes)? {
        Located::One(element) => element,
        Located::None => {
            return Err(expired(
                "act_on_node",
                "the node is no longer in the bound window",
            ));
        }
        Located::Truncated => {
            return Err(os(
                "act_on_node",
                "the bound window is too large to locate the node safely; take a fresh snapshot"
                    .into(),
            ));
        }
    };
    // SAFETY: property reads on a live element; no state is changed.
    if !unsafe { element.CurrentIsEnabled() }.is_ok_and(|enabled| enabled.as_bool()) {
        return Err(os("act_on_node", "the node is disabled".into()));
    }
    if unsafe { element.CurrentIsOffscreen() }.is_ok_and(|offscreen| offscreen.as_bool()) {
        return Err(os("act_on_node", "the node is offscreen".into()));
    }
    if is_password(&element) {
        return Err(os("act_on_node", "the node is a password field".into()));
    }
    // A background action was decided from a snapshot taken without the window in front, so the
    // node may have changed since. Anything the snapshot recorded that no longer matches refuses
    // the action; a facet that can no longer be read counts as a mismatch.
    if let Some(expected) = expected
        && !matches_expectation(&element, expected)
    {
        return Err(expired(
            "act_on_node",
            "the node's state changed since the snapshot; the background action was not run",
        ));
    }
    match action {
        NodeAction::Invoke => {
            // SAFETY: pattern lookup on a live element; a provider may not offer Invoke.
            let pattern = unsafe {
                element.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)
            }
            .map_err(|_| {
                os(
                    "act_on_node",
                    "the node does not offer the invoke pattern".into(),
                )
            })?;
            // SAFETY: activation through the pattern; it does not focus or click.
            unsafe { pattern.Invoke() }.map_err(|error| {
                os(
                    "act_on_node",
                    format!("the node refused the invoke: {error}"),
                )
            })?;
            Ok(Acted {
                result: NodeActionResult {
                    dispatched: true,
                    observed_value: None,
                    value_before: None,
                    state: NodeState::default(),
                    observation: NodeObservation::default(),
                    clipboard: None,
                },
                element,
                window,
                value_pattern: None,
            })
        }
        NodeAction::SetValue(value) => {
            // SAFETY: pattern lookup on a live element; a provider may not offer Value.
            let pattern = unsafe {
                element.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
            }
            .map_err(|_| {
                os(
                    "act_on_node",
                    "the node does not offer the value pattern".into(),
                )
            })?;
            // SAFETY: reads the read-only state; no state is changed.
            if unsafe { pattern.CurrentIsReadOnly() }.is_ok_and(|read_only| read_only.as_bool()) {
                return Err(os("act_on_node", "the node is read-only".into()));
            }
            // SAFETY: sets the value through the pattern; it does not focus or type.
            unsafe { pattern.SetValue(&BSTR::from(value.as_str())) }.map_err(|error| {
                os(
                    "act_on_node",
                    format!("the node refused the value: {error}"),
                )
            })?;
            // The value re-read is deferred to the observation, after this result is reported:
            // a slow read must not turn an applied write into a timeout. The held pattern goes
            // with it so the read needs no second lookup.
            Ok(Acted {
                result: NodeActionResult {
                    dispatched: true,
                    observed_value: None,
                    value_before: None,
                    state: NodeState::default(),
                    observation: NodeObservation::default(),
                    clipboard: None,
                },
                element,
                window,
                value_pattern: Some(pattern),
            })
        }
        NodeAction::Toggle => {
            // SAFETY: pattern lookup on a live element; a provider may not offer Toggle.
            let pattern = unsafe {
                element.GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)
            }
            .map_err(|_| {
                os(
                    "act_on_node",
                    "the node does not offer the toggle pattern".into(),
                )
            })?;
            // SAFETY: flips the toggle state through the pattern; it does not focus or click.
            unsafe { pattern.Toggle() }.map_err(|error| {
                os(
                    "act_on_node",
                    format!("the node refused the toggle: {error}"),
                )
            })?;
            Ok(acted_for_observation(element, window))
        }
        NodeAction::Select => {
            // SAFETY: pattern lookup on a live element; a provider may not offer SelectionItem.
            let pattern = unsafe {
                element.GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(
                    UIA_SelectionItemPatternId,
                )
            }
            .map_err(|_| {
                os(
                    "act_on_node",
                    "the node does not offer the selection pattern".into(),
                )
            })?;
            // SAFETY: selects the node through the pattern; it does not focus or click.
            unsafe { pattern.Select() }.map_err(|error| {
                os(
                    "act_on_node",
                    format!("the node refused the selection: {error}"),
                )
            })?;
            Ok(acted_for_observation(element, window))
        }
        NodeAction::Expand => {
            let pattern = expand_collapse_pattern(&element)?;
            // SAFETY: expands the node through the pattern; it does not focus or click.
            unsafe { pattern.Expand() }.map_err(|error| {
                os(
                    "act_on_node",
                    format!("the node refused to expand: {error}"),
                )
            })?;
            Ok(acted_for_observation(element, window))
        }
        NodeAction::Collapse => {
            let pattern = expand_collapse_pattern(&element)?;
            // SAFETY: collapses the node through the pattern; it does not focus or click.
            unsafe { pattern.Collapse() }.map_err(|error| {
                os(
                    "act_on_node",
                    format!("the node refused to collapse: {error}"),
                )
            })?;
            Ok(acted_for_observation(element, window))
        }
        NodeAction::Scroll(direction) => {
            let pattern = scroll_pattern(&element).ok_or_else(|| {
                os(
                    "act_on_node",
                    "the node does not offer the scroll pattern".into(),
                )
            })?;
            scroll_one_page(&pattern, *direction)?;
            Ok(acted_for_observation(element, window))
        }
        NodeAction::ScrollTo {
            name,
            role,
            direction,
        } => {
            let target = named_descendant(automation, &element, name, role.as_deref())?;
            match target {
                // The node exists in the container's subtree, including outside the viewport.
                // Its own scroll-item pattern is the bound: one call brings it into view.
                Some(target) => {
                    if let Some(pattern) = scroll_item_pattern(&target) {
                        // SAFETY: scrolls the item into view through its pattern; it does not
                        // move the pointer, focus the node or write the clipboard.
                        unsafe { pattern.ScrollIntoView() }.map_err(|error| {
                            os(
                                "act_on_node",
                                format!("the node refused to scroll into view: {error}"),
                            )
                        })?;
                    } else {
                        // No item pattern: one page of the container's own scroll is the
                        // bounded attempt; the handler re-reads and looks for the node again.
                        let pattern = scroll_pattern(&element).ok_or_else(|| {
                            os(
                                "act_on_node",
                                "the node has no scroll-item pattern and the container does not \
                                 offer the scroll pattern"
                                    .into(),
                            )
                        })?;
                        scroll_one_page(&pattern, *direction)?;
                    }
                }
                // The subtree does not hold the node (for example a virtualized list): the same
                // one-page fallback, after which the handler re-reads and searches again.
                None => {
                    let pattern = scroll_pattern(&element).ok_or_else(|| {
                        os(
                            "act_on_node",
                            "the container holds no node with that name and does not offer the \
                             scroll pattern"
                                .into(),
                        )
                    })?;
                    scroll_one_page(&pattern, *direction)?;
                }
            }
            Ok(acted_for_observation(element, window))
        }
        NodeAction::Type(text) => {
            let value_before = type_into(automation, &element, window, pid, text)?;
            let mut acted = acted_for_observation(element, window);
            acted.result.value_before = value_before;
            Ok(acted)
        }
        NodeAction::Paste(text) => {
            let (value_before, clipboard) = paste_into(automation, &element, window, pid, text)?;
            let mut acted = acted_for_observation(element, window);
            acted.result.value_before = value_before;
            acted.result.clipboard = Some(clipboard);
            Ok(acted)
        }
        NodeAction::Key(key) => {
            key_into(automation, &element, window, pid, *key)?;
            Ok(acted_for_observation(element, window))
        }
    }
}

/// Prove the node can take input and focus it, ready for keys. Every target must be keyboard
/// focusable; with `editable`, it must also prove it accepts text, so a read-only or
/// document-shaped node cannot receive keystrokes that would run shortcuts instead. A key acts
/// on any focusable control (a button, a list), so it takes the same focus and foreground checks
/// without the text proof. The foreground is checked before and after the focus: the bound
/// window must be in front, or Tweakie's own panel must be (the user just confirmed there), in
/// which case the bound window is restored to the foreground. Any other app in front aborts
/// without input, and recent user input in the bound window aborts too, because the user is
/// working there. Returns the driver's own read of the value immediately before the keys, which
/// is `None` when the target is not editable and nothing compares values.
fn acquire_focus(
    automation: &IUIAutomation,
    element: &IUIAutomationElement,
    window: HWND,
    pid: u32,
    editable: bool,
) -> Result<Option<String>> {
    // SAFETY: property and pattern reads on a live element; no state is changed.
    if !unsafe { element.CurrentIsKeyboardFocusable() }.is_ok_and(|focusable| focusable.as_bool()) {
        return Err(os(
            "act_on_node",
            "the node cannot take keyboard focus".into(),
        ));
    }
    if editable {
        let text_pattern =
            unsafe { element.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId) }
                .map_err(|_| {
                os(
                    "act_on_node",
                    "the node does not offer the text pattern; nothing was typed".into(),
                )
            })?;
        let value_pattern =
            unsafe { element.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId) }
                .ok();
        let writable_value = match &value_pattern {
            Some(value) => match unsafe { value.CurrentIsReadOnly() } {
                Ok(read_only) if read_only.as_bool() => {
                    return Err(os(
                        "act_on_node",
                        "the node is read-only; nothing was typed".into(),
                    ));
                }
                Ok(_) => true,
                // An unreadable flag proves nothing; fall through to the text range below.
                Err(_) => false,
            },
            None => false,
        };
        // Without a proven-writable value pattern, a document-shaped target can expose
        // TextPattern while accepting no edits: keys sent to it would run page or document
        // shortcuts instead of entering text. The document range's own read-only attribute is
        // the editability proof, and an attribute that cannot be read fails closed.
        if !writable_value {
            let read_only = unsafe { text_pattern.DocumentRange() }
                .ok()
                .and_then(|range| {
                    // SAFETY: an attribute read on a live range; no state is changed.
                    unsafe { range.GetAttributeValue(UIA_IsReadOnlyAttributeId) }.ok()
                })
                .and_then(|value| text_attribute_bool(&value));
            match read_only {
                Some(false) => {}
                Some(true) => {
                    return Err(os(
                        "act_on_node",
                        "the node is read-only; nothing was typed".into(),
                    ));
                }
                None => {
                    return Err(os(
                        "act_on_node",
                        "the node does not prove it accepts text; nothing was typed".into(),
                    ));
                }
            }
        }
    }
    match foreground_relative(window) {
        TypingForeground::Bound => {
            if typing_paused(TypingForeground::Bound, crate::idle::idle_time()) {
                return Err(os(
                    "act_on_node",
                    "the user is typing or using the mouse; nothing was sent".into(),
                ));
            }
        }
        // The confirmation click put our own panel in front. It is the user's go-ahead: restore
        // the bound window, then require that it actually came forward.
        TypingForeground::OwnPanel => {
            // SAFETY: the foreground window belongs to this process, so Windows allows the
            // switch; failure is detected by the check below.
            let _ = unsafe { SetForegroundWindow(window) };
            if foreground_relative(window) != TypingForeground::Bound {
                return Err(os(
                    "act_on_node",
                    "the bound window could not be brought to the foreground; nothing was sent"
                        .into(),
                ));
            }
        }
        _ => {
            return Err(os(
                "act_on_node",
                "the foreground app changed before the input; nothing was sent".into(),
            ));
        }
    }
    // SAFETY: focuses a live element inside the window just verified as foreground.
    unsafe { element.SetFocus() }
        .map_err(|error| os("act_on_node", format!("the node refused focus: {error}")))?;
    if foreground_relative(window) != TypingForeground::Bound {
        return Err(os(
            "act_on_node",
            "the foreground changed while the node was being focused; nothing was sent".into(),
        ));
    }
    // SAFETY: reads the element's focus property; no state is changed.
    if !unsafe { element.CurrentHasKeyboardFocus() }.is_ok_and(|focused| focused.as_bool()) {
        return Err(os(
            "act_on_node",
            "the node did not take keyboard focus; nothing was sent".into(),
        ));
    }
    // The driver's own before read is what verification compares against: a snapshot omits an
    // empty value, so it cannot tell an empty field from an unreadable one. An unreadable read
    // stays `None` and leaves the action unverified rather than guessing. Only an editable target
    // is compared, so a key pays for no value read.
    let before = if editable {
        try_read_value(element).map(|value| bounded_verbatim(&value, MAX_INPUT_VALUE_CHARS))
    } else {
        None
    };
    // Read the focus owner last, immediately before the keys go out: keys follow whatever holds
    // keyboard focus, and a document can hand it to a field the node check never saw. Fail
    // closed: the read must succeed, stay in the bound window, and not be a password field.
    let focused = match unsafe { automation.GetFocusedElement() } {
        Ok(focused) => focused,
        Err(_) => {
            return Err(os(
                "act_on_node",
                "the focused element could not be read; nothing was sent".into(),
            ));
        }
    };
    // Web content in WebView2, CEF or Electron hosts reports the helper process, so the process
    // check alone would refuse the very field the bound window hosts; the window containment
    // check accepts it the same way a click does. Identity is proven separately below.
    if !belongs_to(&focused, pid) && !inside_window(automation, &focused, window.0 as isize) {
        return Err(os(
            "act_on_node",
            "keyboard focus left the bound window; nothing was sent".into(),
        ));
    }
    // Keys follow focus, so the focused element must still be the node this call focused. A
    // control in the same app can take focus during the before read; identity, not just the
    // process, is what tells the two apart.
    let focused_is_target = unsafe { automation.CompareElements(&focused, element) }
        .map(|same| same.as_bool())
        .unwrap_or(false);
    if !focused_is_target {
        return Err(os(
            "act_on_node",
            "keyboard focus moved to another control; nothing was sent".into(),
        ));
    }
    if is_password(&focused) {
        return Err(os(
            "act_on_node",
            "the focused control is a password field; nothing was sent".into(),
        ));
    }
    Ok(before)
}

/// Focus `element` and type `text` as input. Everything before the keys is proven by
/// [`acquire_focus`]; the text never appears in an error message.
fn type_into(
    automation: &IUIAutomation,
    element: &IUIAutomationElement,
    window: HWND,
    pid: u32,
    text: &str,
) -> Result<Option<String>> {
    let before = acquire_focus(automation, element, window, pid, true)?;
    match crate::send_text::send_text(text) {
        Ok(()) => Ok(before),
        // Input injection was blocked (an elevated or UIPI-restricted foreground): the target
        // is reachable but refused, so this is a failure, not an unsupported verb.
        Err(crate::send_text::SendError::Refused) => Err(os(
            "act_on_node",
            "the system refused the synthetic input; nothing was typed".into(),
        )),
        Err(crate::send_text::SendError::Partial) => Err(os(
            "act_on_node",
            "the system accepted only part of the text input; some text may have been typed".into(),
        )),
    }
}

/// Focus `element` and send one allowlisted key. Everything before the key is proven by
/// [`acquire_focus`]; a key acts on any focusable control, so no text proof is taken.
fn key_into(
    automation: &IUIAutomation,
    element: &IUIAutomationElement,
    window: HWND,
    pid: u32,
    key: driver::NodeKey,
) -> Result<()> {
    acquire_focus(automation, element, window, pid, false)?;
    match crate::send_text::send_key(key) {
        Ok(()) => Ok(()),
        // Input injection was blocked (an elevated or UIPI-restricted foreground): the target
        // is reachable but refused, so this is a failure, not an unsupported verb.
        Err(crate::send_text::SendError::Refused) => Err(os(
            "act_on_node",
            "the system refused the synthetic input; the key was not sent".into(),
        )),
        Err(crate::send_text::SendError::Partial) => Err(os(
            "act_on_node",
            "the system accepted only part of the key input; the key press may be incomplete"
                .into(),
        )),
    }
}

/// Save the clipboard, write `text`, focus `element` and paste into it. A clipboard holding more
/// than text is refused untouched, and the write refuses a copy newer than the save. The focus
/// checks run after the write and immediately before the chord, so the clipboard is theirs for
/// the shortest possible window. The original goes back only after the target's own value read
/// shows the pasted text, so a slow target can never be handed the previous clipboard; a target
/// that never reports the text leaves the clipboard holding it and the receipt says so. The
/// restore is compared and read back, so a copy another program made in between is reported,
/// never overwritten. Returns the before value and what the clipboard saw.
fn paste_into(
    automation: &IUIAutomation,
    element: &IUIAutomationElement,
    window: HWND,
    pid: u32,
    text: &str,
) -> Result<(Option<String>, driver::ClipboardOutcome)> {
    let saved = crate::clipboard::save().map_err(|error| match error {
        crate::clipboard::SaveError::NotText => os(
            "act_on_node",
            "the clipboard holds something other than text; nothing was pasted".into(),
        ),
        crate::clipboard::SaveError::Unavailable(message) => {
            os("act_on_node", format!("{message}; nothing was pasted"))
        }
    })?;
    // The write happens right after the save and before the focus checks, so the clipboard is
    // ours for as short a window as possible; the checks then run immediately before the chord.
    // A write that finds a newer copy refuses instead of overwriting it.
    if let Err(error) = crate::clipboard::write(&saved, text) {
        return Err(os(
            "act_on_node",
            match error {
                crate::clipboard::WriteError::Changed => {
                    "the clipboard changed after it was saved; nothing was pasted".into()
                }
                crate::clipboard::WriteError::Untouched(message) => {
                    format!("{message}; nothing was pasted")
                }
                crate::clipboard::WriteError::Failed(message) => {
                    // Only an empty clipboard or our own text may be replaced now; a copy that
                    // appeared after the failure is left alone and the message says so.
                    let note = crate::clipboard::put_back(&saved, text);
                    format!("{message}; nothing was pasted{}", restore_note(note))
                }
            },
        ));
    }
    // Count the text's occurrences before the chord goes out: after the chord a fast target may
    // already have pasted, which would make the before-count include the new text and hide the
    // paste. The count reads a wide text window (not the model-facing value cap); a long
    // document can hold the pasted text far past the verification window, and this read never
    // leaves the driver. A missing count proves nothing, so the clipboard is left for the target.
    // The wide read runs before the focus checks so that only the cheap clipboard check stands
    // between those checks and the chord; a read that long after `acquire_focus` would widen
    // the window in which focus can move away from the target.
    let seen_before =
        try_read_value_capped(element, PASTE_READ_CHARS).map(|value| value.matches(text).count());
    let before = match acquire_focus(automation, element, window, pid, true) {
        Ok(before) => before,
        Err(error) => {
            let note = crate::clipboard::restore(&saved, text);
            return Err(os(
                "act_on_node",
                format!("{}{}", error.issue().message, restore_note(note)),
            ));
        }
    };
    // Last check before the keys: if a copy replaced the written text after the write, Ctrl+V
    // would paste that copy instead. Leave the newer copy alone; it is not ours to restore over.
    match crate::clipboard::holds(text) {
        Some(true) => {}
        Some(false) => {
            return Err(os(
                "act_on_node",
                "the clipboard changed after the text was written; nothing was pasted".into(),
            ));
        }
        None => {
            // The check reached no answer; try to give the original back, since the written text
            // may still be there.
            let note = crate::clipboard::restore(&saved, text);
            return Err(os(
                "act_on_node",
                format!(
                    "the clipboard could not be checked before the paste; nothing was pasted{}",
                    restore_note(note)
                ),
            ));
        }
    }
    let chord = crate::send_text::send_paste_chord();
    if let Err(error) = chord {
        let note = crate::clipboard::restore(&saved, text);
        let message = match error {
            crate::send_text::SendError::Refused => {
                "the system refused the synthetic input; nothing was pasted"
            }
            crate::send_text::SendError::Partial => {
                "the system accepted only part of the paste input; the text may be incomplete"
            }
        };
        return Err(os(
            "act_on_node",
            format!("{message}{}", restore_note(note)),
        ));
    }
    // The target applies WM_PASTE on its own thread. Restoring on a timer could hand a slow
    // target the previous clipboard instead of the requested text, so the clipboard stays until
    // the target's own value read shows the text. A target that never reports it keeps the
    // clipboard holding the pasted text rather than risking the wrong content in the field.
    if !paste_consumed(element, seen_before, text) {
        return Ok((
            before,
            driver::ClipboardOutcome {
                changed: true,
                restored: Some(false),
                left_for_target: true,
            },
        ));
    }
    let restored = crate::clipboard::restore(&saved, text).is_ok();
    Ok((
        before,
        driver::ClipboardOutcome {
            changed: true,
            restored: Some(restored),
            left_for_target: false,
        },
    ))
}

/// The clipboard state a refused paste left behind, for the message that reports the refusal.
/// A copy that appeared after the failure was deliberately left alone, which is not a restore
/// failure and is reported as such.
fn restore_note(state: std::result::Result<(), crate::clipboard::RestoreError>) -> &'static str {
    match state {
        Ok(()) => "; the clipboard was restored",
        Err(crate::clipboard::RestoreError::Changed) => {
            "; the clipboard changed and was left alone"
        }
        Err(crate::clipboard::RestoreError::Failed) => "; the clipboard could not be restored",
    }
}

/// Whether the target read the pasted text, judged by the node's own value reporting a new
/// occurrence of it within the bounded wait. Both counts read the same wide text window, so a
/// long document can still show the text it pasted. The check is deliberately conservative: a
/// missing before count, an unchanged or an unreadable value does not prove the paste was
/// consumed.
fn paste_consumed(element: &IUIAutomationElement, seen_before: Option<usize>, text: &str) -> bool {
    let Some(seen_before) = seen_before else {
        return false;
    };
    let deadline = Instant::now() + PASTE_READ_BACK;
    loop {
        if let Some(after) = try_read_value_capped(element, PASTE_READ_CHARS)
            && after.matches(text).count() > seen_before
        {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(PASTE_POLL);
    }
}

/// What the foreground window is, relative to the window a type is bound to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TypingForeground {
    /// The bound window itself (or a child of it) is in front.
    Bound,
    /// Tweakie's own process is in front: the user answered a card in the panel.
    OwnPanel,
    /// Another app is in front.
    Elsewhere,
    /// There is no foreground window.
    None,
}

/// Classify one foreground reading. The bound window wins over the pid rule, so a window of
/// Tweakie's own process is only the panel when it is not the bound window.
fn typing_foreground(
    foreground: HWND,
    foreground_pid: u32,
    bound: HWND,
    own_pid: u32,
) -> TypingForeground {
    if foreground.is_invalid() {
        TypingForeground::None
    } else if foreground == bound {
        TypingForeground::Bound
    } else if foreground_pid == own_pid {
        TypingForeground::OwnPanel
    } else {
        TypingForeground::Elsewhere
    }
}

/// The foreground root relative to the bound window, read fresh.
fn foreground_relative(bound: HWND) -> TypingForeground {
    // SAFETY: no arguments; returns the current foreground window or null.
    let foreground = unsafe { GetForegroundWindow() };
    if foreground.is_invalid() {
        return TypingForeground::None;
    }
    // SAFETY: `foreground` is a live window handle; the ancestor query changes nothing.
    let root = unsafe { GetAncestor(foreground, GA_ROOT) };
    let root = if root.is_invalid() { foreground } else { root };
    let mut pid = 0u32;
    // SAFETY: `pid` is a valid out-pointer.
    unsafe { GetWindowThreadProcessId(root, Some(&mut pid)) };
    typing_foreground(root, pid, bound, std::process::id())
}

/// How recently the user must have touched the keyboard or mouse for a type in the bound window
/// to be refused: the user is working there and synthetic input would race them.
const TYPE_IDLE_GUARD: Duration = Duration::from_millis(500);

/// How long the observation waits before reading a type's value back, so a target that has not
/// processed the queued keys yet is not misreported as unchanged.
const TYPE_SETTLE: Duration = Duration::from_millis(25);

/// How long a paste waits for the target to read the clipboard before giving up and leaving the
/// pasted text in place. The target applies the pending paste on its own thread; restoring on a
/// fixed timer would hand a slow target the original text instead of the requested one, so the
/// restore waits for the target's own value read to show the result.
const PASTE_READ_BACK: Duration = Duration::from_millis(500);

/// How often that wait re-reads the target's value. A wide read can copy a whole document, so
/// the poll is slower than the type settle; a paste is detected within one interval.
const PASTE_POLL: Duration = Duration::from_millis(50);

/// Characters the paste consumption check reads through the text pattern. It is far larger than
/// the model-facing value cap because this text never leaves the driver and a document can hold
/// the pasted text past the verification window. Beyond this window the paste is unproven and
/// the clipboard stays with the target, which is the safe direction.
const PASTE_READ_CHARS: usize = 1_048_576;

/// Whether recent input in the bound window pauses typing. An unreadable idle time is no signal,
/// like the content write's guard; the panel case is exempt because its click is the go-ahead.
fn typing_paused(
    foreground: TypingForeground,
    idle: std::result::Result<Option<Duration>, DriverError>,
) -> bool {
    matches!(foreground, TypingForeground::Bound)
        && matches!(idle, Ok(Some(idle)) if idle < TYPE_IDLE_GUARD)
}

/// The Scroll pattern, when the provider offers one.
fn scroll_pattern(element: &IUIAutomationElement) -> Option<IUIAutomationScrollPattern> {
    // SAFETY: pattern lookup on a live element; no state is changed.
    unsafe { element.GetCurrentPatternAs::<IUIAutomationScrollPattern>(UIA_ScrollPatternId) }.ok()
}

/// The ScrollItem pattern, when the provider offers one.
fn scroll_item_pattern(element: &IUIAutomationElement) -> Option<IUIAutomationScrollItemPattern> {
    // SAFETY: pattern lookup on a live element; no state is changed.
    unsafe {
        element.GetCurrentPatternAs::<IUIAutomationScrollItemPattern>(UIA_ScrollItemPatternId)
    }
    .ok()
}

/// One page through the container's scroll pattern: its large increment on the axis the
/// direction moves, and no amount on the other. A pattern that reports the axis unscrollable
/// would accept the call and do nothing, so it is refused by name instead of dispatched.
fn scroll_one_page(pattern: &IUIAutomationScrollPattern, direction: ScrollDirection) -> Result<()> {
    let (horizontal, vertical) = match direction {
        ScrollDirection::Up => (ScrollAmount_NoAmount, ScrollAmount_LargeDecrement),
        ScrollDirection::Down => (ScrollAmount_NoAmount, ScrollAmount_LargeIncrement),
        ScrollDirection::Left => (ScrollAmount_LargeDecrement, ScrollAmount_NoAmount),
        ScrollDirection::Right => (ScrollAmount_LargeIncrement, ScrollAmount_NoAmount),
    };
    // SAFETY: reads the pattern's scrollable flag; no state is changed.
    let scrollable = match direction {
        ScrollDirection::Up | ScrollDirection::Down => unsafe {
            pattern.CurrentVerticallyScrollable()
        },
        ScrollDirection::Left | ScrollDirection::Right => unsafe {
            pattern.CurrentHorizontallyScrollable()
        },
    }
    .map_err(|error| {
        os(
            "act_on_node",
            format!("the scroll state could not be read: {error}"),
        )
    })?;
    if !scrollable.as_bool() {
        return Err(os(
            "act_on_node",
            format!("the node does not scroll {}", direction.as_str()),
        ));
    }
    // SAFETY: scrolls through the pattern; it does not move the pointer, focus the node or
    // write the clipboard.
    unsafe { pattern.Scroll(horizontal, vertical) }.map_err(|error| {
        os(
            "act_on_node",
            format!("the node refused to scroll: {error}"),
        )
    })
}

/// The one descendant of `container` whose name the snapshot renders as `name` and whose role
/// matches `role` when one is given. The search includes nodes outside the viewport, which the
/// snapshot walk skips. Both names are compared through [`snapshot_name_matches`], so a request
/// copied from the snapshot matches even when the live name is padded, escaped or over the
/// display cap, and duplicates are decided on that one rule. The walk is bounded by the
/// node-action budget, so a provider cannot make the search overrun the request timeout; a cut
/// walk returns what it has, leaving the caller's one-page fallback.
fn named_descendant(
    automation: &IUIAutomation,
    container: &IUIAutomationElement,
    name: &str,
    role: Option<&str>,
) -> Result<Option<IUIAutomationElement>> {
    // SAFETY: builds the control-view condition on a live client, as the snapshot walk does.
    let condition = unsafe { automation.ControlViewCondition() }.map_err(|error| {
        os(
            "act_on_node",
            format!("could not build the control view: {error}"),
        )
    })?;
    let deadline = Instant::now() + NODE_ACTION_WALK_BUDGET;
    // The budget is charged per element inspected, not per element queued, so a wide container
    // still has its first children read.
    let mut budget = MAX_TREE_NODES as usize;
    let mut pending = direct_children(container, &condition, budget, deadline);
    let mut matches = Vec::new();
    while let Some(element) = pending.pop() {
        if budget == 0 || Instant::now() >= deadline {
            break;
        }
        budget -= 1;
        let live = property(unsafe { element.CurrentName() });
        if role.is_none_or(|role| role_matches(&element, role))
            && snapshot_name_matches(&live, name)
        {
            matches.push(element.clone());
            if matches.len() > 1 {
                break;
            }
        }
        // Queue only children the remaining budget could still inspect after the elements already
        // waiting, so one wide node cannot crowd out its siblings.
        let allowance = budget.saturating_sub(pending.len());
        pending.extend(direct_children(&element, &condition, allowance, deadline));
    }
    unique(matches, name)
}

/// The element's direct children in the control view, reversed so a stack pops them in order. One
/// node can report thousands of children, so no more than the `allowance` the walk still has are
/// read, inside the deadline: the node budget bounds provider calls, not only the loop after them.
fn direct_children(
    element: &IUIAutomationElement,
    condition: &IUIAutomationCondition,
    allowance: usize,
    deadline: Instant,
) -> Vec<IUIAutomationElement> {
    // SAFETY: reads the element's direct children; no state is changed.
    let Ok(found) = (unsafe { element.FindAll(TreeScope_Children, condition) }) else {
        return Vec::new();
    };
    let count = unsafe { found.Length() }.unwrap_or(0);
    let scan = count.min(allowance.min(i32::MAX as usize) as i32);
    let mut children = Vec::new();
    for index in 0..scan {
        if Instant::now() >= deadline {
            break;
        }
        if let Ok(child) = unsafe { found.GetElement(index) } {
            children.push(child);
        }
    }
    children.reverse();
    children
}

fn unique(
    mut matches: Vec<IUIAutomationElement>,
    name: &str,
) -> Result<Option<IUIAutomationElement>> {
    match matches.len() {
        0 => Ok(None),
        1 => Ok(matches.pop()),
        _ => Err(DriverError::Ambiguous {
            operation: "act_on_node",
            message: format!("more than one node is named `{name}` in the container"),
        }),
    }
}

/// Whether the element's role, as the snapshot text prints it, is `role`. Both the normalized
/// role name and the platform's own name are accepted, so a model that copies either matches.
fn role_matches(element: &IUIAutomationElement, role: &str) -> bool {
    let Ok(control_type) = (unsafe { element.CurrentControlType() }) else {
        return false;
    };
    let (normalized, platform) = classify(control_type.0);
    format!("{normalized:?}") == role || platform == role
}

/// The ExpandCollapse pattern, or the refusal naming it.
fn expand_collapse_pattern(
    element: &IUIAutomationElement,
) -> Result<IUIAutomationExpandCollapsePattern> {
    // SAFETY: pattern lookup on a live element; a provider may not offer ExpandCollapse.
    unsafe {
        element
            .GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(UIA_ExpandCollapsePatternId)
    }
    .map_err(|_| {
        os(
            "act_on_node",
            "the node does not offer the expand/collapse pattern".into(),
        )
    })
}

/// A state verb's result: the call was accepted; everything else is read by the deferred
/// observation, so a slow read cannot turn it into an error.
fn acted_for_observation(element: IUIAutomationElement, window: HWND) -> Acted {
    Acted {
        result: NodeActionResult {
            dispatched: true,
            observed_value: None,
            value_before: None,
            state: NodeState::default(),
            observation: NodeObservation::default(),
            clipboard: None,
        },
        element,
        window,
        value_pattern: None,
    }
}

/// The action result and the live target kept for the observation, which runs only after the
/// result has been reported.
struct Acted {
    result: NodeActionResult,
    element: IUIAutomationElement,
    window: HWND,
    value_pattern: Option<IUIAutomationValuePattern>,
}

/// Observe the target after its action result is already on its way to the caller. The window
/// check is local; one provider read answers presence and focus, and the acted verb's own state
/// is re-read when it has one. A failed read stays unknown rather than claiming the target
/// vanished. Everything runs after the reply under the caller's short budget, so a slow read can
/// only lose facets; it cannot turn an applied action into a timeout, and once the budget is
/// spent the remaining reads are skipped so the worker is freed for the next request.
fn observe_target(
    element: &IUIAutomationElement,
    window: HWND,
    action: &NodeAction,
    value_pattern: Option<&IUIAutomationValuePattern>,
    deadline: Instant,
) -> NodeObservation {
    // SAFETY: a local window query; no state is changed.
    if !unsafe { IsWindow(Some(window)) }.as_bool() {
        return NodeObservation {
            target_present: Some(false),
            window_exists: Some(false),
            focused: None,
            ..NodeObservation::default()
        };
    }
    // A spent budget is unknown, not absent: the reads below would only delay the worker.
    let Some(()) = ready(deadline) else {
        return NodeObservation {
            window_exists: Some(true),
            ..NodeObservation::default()
        };
    };
    // SAFETY: reads the element's focus property; no state is changed.
    let focus = unsafe { element.CurrentHasKeyboardFocus() }.ok();
    let mut observation = NodeObservation {
        target_present: focus.map(|_| true),
        window_exists: Some(true),
        focused: focus.map(|focused| focused.as_bool()),
        ..NodeObservation::default()
    };
    // Only the acted verb's own state is re-read; a registration the node also has stays
    // unknown instead of being sampled for free.
    let read = ready(deadline).is_some();
    match action {
        NodeAction::Invoke => {}
        NodeAction::SetValue(_) => {
            observation.value = value_pattern
                .filter(|_| read)
                .and_then(|pattern| {
                    // SAFETY: value read on a live element and a held pattern; no state is
                    // changed.
                    unsafe { pattern.CurrentValue() }.ok()
                })
                .map(|value| bounded_verbatim(&value.to_string(), MAX_ACTION_VALUE_CHARS));
        }
        NodeAction::Type(_) | NodeAction::Paste(_) => {
            // A short settle lets a busy target drain the queued keystrokes before the provider
            // answers; the read uses the same value-then-text fallback as the before read, so
            // a TextPattern-only editor can still verify. A spent budget skips the wait so the
            // shared worker is not held for a read that will not run.
            if read && ready(deadline).is_some() {
                std::thread::sleep(TYPE_SETTLE);
            }
            observation.value = read
                .then(|| {
                    ready(deadline)?;
                    try_read_value(element)
                })
                .flatten()
                .map(|value| bounded_verbatim(&value, MAX_INPUT_VALUE_CHARS));
        }
        NodeAction::Toggle => {
            observation.toggled = read
                .then(|| {
                    // SAFETY: pattern lookup on a live element; no state is changed.
                    unsafe {
                        element
                            .GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)
                    }
                    .ok()
                })
                .flatten()
                .and_then(|pattern| {
                    ready(deadline)?;
                    // SAFETY: state read on a live element; no state is changed.
                    unsafe { pattern.CurrentToggleState() }.ok()
                })
                .and_then(toggle_state);
        }
        NodeAction::Select => {
            observation.selected = read
                .then(|| {
                    // SAFETY: pattern lookup on a live element; no state is changed.
                    unsafe {
                        element.GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(
                            UIA_SelectionItemPatternId,
                        )
                    }
                    .ok()
                })
                .flatten()
                .and_then(|pattern| {
                    ready(deadline)?;
                    // SAFETY: state read on a live element; no state is changed.
                    unsafe { pattern.CurrentIsSelected() }.ok()
                })
                .map(|selected| selected.as_bool());
        }
        // A scroll and a key have no target state to re-read; presence and focus above are
        // their whole observation. A scroll-to re-reads the container, not the brought-in node.
        NodeAction::Scroll(_) | NodeAction::ScrollTo { .. } | NodeAction::Key(_) => {}
        NodeAction::Expand | NodeAction::Collapse => {
            observation.expanded = read
                .then(|| {
                    // SAFETY: pattern lookup on a live element; no state is changed.
                    unsafe {
                        element.GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(
                            UIA_ExpandCollapsePatternId,
                        )
                    }
                    .ok()
                })
                .flatten()
                .and_then(|pattern| {
                    ready(deadline)?;
                    // SAFETY: state read on a live element; no state is changed.
                    unsafe { pattern.CurrentExpandCollapseState() }.ok()
                })
                .and_then(expand_state);
        }
    }
    observation
}

/// Whether the located node still looks the way the background decision saw it. Only the facets
/// the snapshot recorded are compared; a facet that can no longer be read counts as a mismatch,
/// because the action must not run on a node it cannot verify. A password value fails closed.
fn matches_expectation(element: &IUIAutomationElement, expected: &NodeExpectation) -> bool {
    // SAFETY: property and pattern reads on a live element; no state is changed.
    let enabled = unsafe { element.CurrentIsEnabled() }.is_ok_and(|enabled| enabled.as_bool());
    if enabled != expected.enabled {
        return false;
    }
    let state = &expected.state;
    if let Some(toggled) = state.toggled {
        let Ok(pattern) = (unsafe {
            element.GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)
        }) else {
            return false;
        };
        // SAFETY: state read on a live element; no state is changed.
        let now = unsafe { pattern.CurrentToggleState() }
            .ok()
            .and_then(toggle_state);
        if now != Some(toggled) {
            return false;
        }
    }
    if let Some(selected) = state.selected {
        let Ok(pattern) = (unsafe {
            element.GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(
                UIA_SelectionItemPatternId,
            )
        }) else {
            return false;
        };
        // SAFETY: state read on a live element; no state is changed.
        let now = unsafe { pattern.CurrentIsSelected() }
            .ok()
            .map(|selected| selected.as_bool());
        if now != Some(selected) {
            return false;
        }
    }
    if let Some(expanded) = state.expanded {
        let Ok(pattern) = (unsafe {
            element.GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(
                UIA_ExpandCollapsePatternId,
            )
        }) else {
            return false;
        };
        // SAFETY: state read on a live element; no state is changed.
        let now = unsafe { pattern.CurrentExpandCollapseState() }
            .ok()
            .and_then(expand_state);
        if now != Some(expanded) {
            return false;
        }
    }
    if let Some(value) = &state.value {
        if is_password(element) {
            return false;
        }
        // Compare through the same read the snapshot recorded for this role, so a provider that
        // answers only through TextPattern or pads its value is not a false conflict.
        let now = if expected.role == UiRole::TextField {
            snapshot_value(element)
        } else {
            pattern_value(element)
        };
        if now.as_ref() != Some(value) {
            return false;
        }
    }
    true
}

/// Walk the window's control view in the same order as `ui_tree` — pre-order, children in index
/// order, offscreen elements skipped — and return the node the snapshot labelled with `id`.
/// `ui_tree` gives a stable id to the first node that computes it and a positional fallback to
/// later duplicates, so the first occurrence here whose identity equals `id` is that node. A
/// positional fallback is never mapped by position.
fn locate(
    root: &IUIAutomationElement,
    condition: &IUIAutomationCondition,
    id: &str,
    max_depth: u32,
    max_nodes: u32,
) -> Result<Located> {
    let Some(runtime) = identity_kind(id) else {
        return Ok(Located::None);
    };
    let mut walk = Locate {
        condition,
        target: id,
        runtime,
        used: HashSet::new(),
        max_depth,
        remaining: max_nodes,
        deadline: Instant::now() + NODE_ACTION_WALK_BUDGET,
    };
    Ok(match walk.node(root, 0) {
        Search::Found(element) => Located::One(element),
        Search::NotFound => Located::None,
        Search::Truncated => Located::Truncated,
    })
}

/// Whether an identity the snapshot emitted can be re-located: `Some(true)` for a runtime id,
/// `Some(false)` for an AutomationId-derived id, `None` for a positional fallback, which is never
/// mapped by position.
fn identity_kind(id: &str) -> Option<bool> {
    if id.starts_with("uia-rt:") {
        Some(true)
    } else if id.starts_with("uia-auto:") {
        Some(false)
    } else {
        None
    }
}

enum Search {
    Found(IUIAutomationElement),
    NotFound,
    Truncated,
}

struct Locate<'a> {
    condition: &'a IUIAutomationCondition,
    target: &'a str,
    runtime: bool,
    /// Stable ids already claimed in this walk, mirroring `Walk::used_ids`.
    used: HashSet<String>,
    /// The depth and node bounds the snapshot was read with. Counting them the same way makes
    /// the walk visit the same nodes, so a deeper duplicate the read never labelled stays
    /// unlabelled here.
    max_depth: u32,
    remaining: u32,
    deadline: Instant,
}

impl Locate<'_> {
    fn node(&mut self, element: &IUIAutomationElement, depth: u32) -> Search {
        if let Some(identity) = platform_identity(element, self.runtime) {
            // Only the first node to compute an identity owns it; a duplicate is a positional
            // fallback in the snapshot and must not steal the first occurrence's id.
            if self.used.insert(identity.clone()) && identity == self.target {
                return Search::Found(element.clone());
            }
        }
        // `Walk` assigns the node's identity before checking its budget; mirror the order, then
        // stop exactly where the read stopped.
        if self.remaining == 0 || Instant::now() >= self.deadline {
            return Search::Truncated;
        }
        self.remaining -= 1;
        if depth >= self.max_depth {
            return Search::NotFound;
        }
        // SAFETY: reads the element's direct children; no state is changed.
        let Ok(children) = (unsafe { element.FindAll(TreeScope_Children, self.condition) }) else {
            return Search::NotFound;
        };
        let count = unsafe { children.Length() }.unwrap_or(0);
        for index in 0..children_to_scan(count, self.remaining) {
            if self.remaining == 0 || Instant::now() >= self.deadline {
                return Search::Truncated;
            }
            let Ok(child) = (unsafe { children.GetElement(index) }) else {
                continue;
            };
            // `ui_tree` skips offscreen elements, so they were never labelled either.
            if unsafe { child.CurrentIsOffscreen() }.is_ok_and(|offscreen| offscreen.as_bool()) {
                continue;
            }
            match self.node(&child, depth + 1) {
                Search::NotFound => {}
                outcome => return outcome,
            }
        }
        Search::NotFound
    }
}

/// The identity `ui_tree` would emit for this element. A runtime id wins; when the snapshot
/// emitted an AutomationId identity, a node that has a runtime id was labelled with that id
/// instead and cannot own the AutomationId identity.
fn platform_identity(element: &IUIAutomationElement, runtime: bool) -> Option<String> {
    let runtime_id = runtime_id(element);
    if runtime {
        return runtime_id.filter(|id| id.starts_with("uia-rt:"));
    }
    if runtime_id.is_some() {
        return None;
    }
    let control_type = unsafe { element.CurrentControlType() }
        .map(|kind| kind.0)
        .ok();
    let (_, platform_role) = control_type.map(classify)?;
    let name = non_empty(bounded(
        &property(unsafe { element.CurrentName() }),
        MAX_NODE_NAME_CHARS,
    ));
    stable_node_id(
        Some(property(unsafe { element.CurrentAutomationId() })),
        &platform_role,
        name.as_deref(),
    )
    .map(|id| id.0)
}

// ---- UI tree ---------------------------------------------------------------------------

/// Walk `window`'s control view. The root is the window's element; children follow in tree order
/// until `max_depth` or `max_nodes` stops the walk. The caller resolves and checks this window
/// against the excluded-app policy, so a focus change cannot swap in another app's tree.
fn ui_tree(automation: &IUIAutomation, request: UiTreeRequest, window: isize) -> Result<UiNode> {
    let (max_depth, max_nodes) = tree_limits(&request);
    let window = HWND(window as *mut _);
    if window.is_invalid() {
        return Ok(UiNode::default());
    }
    // SAFETY: reads the window's element from a live client.
    let root = unsafe { automation.ElementFromHandle(window) }.map_err(|error| {
        os(
            "ui_tree",
            format!("could not open the foreground window: {error}"),
        )
    })?;
    let display = crate::screen::window_monitor_rect(window);
    // SAFETY: builds the control-view condition on a live client.
    let condition = unsafe { automation.ControlViewCondition() }.map_err(|error| {
        os(
            "ui_tree",
            format!("could not build the control view: {error}"),
        )
    })?;

    let mut walk = Walk {
        condition: &condition,
        display,
        max_depth,
        deadline: Instant::now() + UI_TREE_WALK_BUDGET,
        used_ids: HashSet::new(),
    };
    let mut remaining = max_nodes;
    Ok(walk.node(&root, 0, "r", &mut remaining))
}

/// Find the menu window the bound window opened and read it with `ui_tree`'s walk. The caller
/// resolved and checked the bound window; the menu must belong to the same process.
fn popup_tree(
    automation: &IUIAutomation,
    popup: PopupTreeRequest,
    window: isize,
) -> Result<PopupTree> {
    let owner = HWND(window as *mut _);
    if owner.is_invalid() {
        return Err(DriverError::Expired {
            operation: "popup_tree",
            message: "the window the menu was opened from is gone".into(),
        });
    }
    let menu = crate::process::menu_window(popup.expected_pid, owner, popup.wait, &popup.before)?;
    // A menu dismissed between discovery and the walk is an expired read, not a system failure.
    if !crate::process::window_alive(menu, popup.expected_pid) {
        return Err(DriverError::Expired {
            operation: "popup_tree",
            message: "the menu window closed before its tree could be read".into(),
        });
    }
    let root = match ui_tree(
        automation,
        UiTreeRequest {
            max_depth: popup.max_depth,
            max_nodes: popup.max_nodes,
            ..UiTreeRequest::default()
        },
        menu.0 as usize as isize,
    ) {
        Ok(root) => root,
        Err(error) => {
            return Err(if crate::process::window_alive(menu, popup.expected_pid) {
                error
            } else {
                DriverError::Expired {
                    operation: "popup_tree",
                    message: "the menu window closed before its tree could be read".into(),
                }
            });
        }
    };
    Ok(PopupTree { window: menu, root })
}

/// The caps a caller asked for, clamped to what the driver is willing to spend.
fn tree_limits(request: &UiTreeRequest) -> (u32, u32) {
    (
        request.max_depth.min(MAX_TREE_DEPTH),
        request.max_nodes.clamp(1, MAX_TREE_NODES),
    )
}

struct Walk<'a> {
    condition: &'a IUIAutomationCondition,
    display: Option<RECT>,
    max_depth: u32,
    deadline: Instant,
    /// Stable ids already emitted in this tree. A provider may repeat an AutomationId; the
    /// second occurrence is addressed by position and marked fallback instead of colliding.
    used_ids: HashSet<String>,
}

impl Walk<'_> {
    fn node(
        &mut self,
        element: &IUIAutomationElement,
        depth: u32,
        path: &str,
        remaining: &mut u32,
    ) -> UiNode {
        let mut node = node_from(element, self.display);
        assign_identity(&mut node, path, &mut self.used_ids);
        if *remaining == 0 || Instant::now() >= self.deadline {
            node.truncated = true;
            return node;
        }
        // This node owns one unit of the budget; only a child left unread is a cut.
        *remaining -= 1;
        // One pattern probe per interactive node, inside the shared 8 s budget and only after
        // this node owns budget. A node reached later keeps an empty action set and unknown state
        // (unknown, not unsupported). A probe cut off by the deadline is a cut: the walk stops
        // here and the tree is partial, rather than leaving an unprobed node looking complete.
        if should_probe(node.role, self.deadline) {
            match probe_node(element, node.role, self.deadline) {
                Some(probed) => {
                    node.actions = probed.actions;
                    node.state = probed.state;
                    // A text field's value was read once already; reuse it instead of a second
                    // cross-process read.
                    if node.role == UiRole::TextField {
                        node.state.value = node.value.clone();
                    }
                }
                None => {
                    node.truncated = true;
                    return node;
                }
            }
        }
        if depth >= self.max_depth {
            node.truncated = self.has_visible_children(element, *remaining);
            return node;
        }
        // No provider call past the budget: degrade to a partial tree instead of overrunning
        // the request timeout.
        if Instant::now() >= self.deadline {
            node.truncated = true;
            return node;
        }
        // SAFETY: reads the element's direct children; no state is changed.
        let Ok(children) = (unsafe { element.FindAll(TreeScope_Children, self.condition) }) else {
            return node;
        };
        let count = unsafe { children.Length() }.unwrap_or(0);
        let scan = children_to_scan(count, *remaining);
        if count > scan {
            // Children beyond the scan allowance were not examined at all, whatever their
            // visibility; the subtree is partial.
            node.truncated = true;
        }
        for index in 0..scan {
            if *remaining == 0 || Instant::now() >= self.deadline {
                node.truncated = true;
                break;
            }
            let Ok(child) = (unsafe { children.GetElement(index) }) else {
                continue;
            };
            // Offscreen elements (virtualized lists, hidden menus) only add noise and cost.
            if unsafe { child.CurrentIsOffscreen() }.is_ok_and(|offscreen| offscreen.as_bool()) {
                continue;
            }
            let child_path = format!("{path}/{}", node.children.len());
            node.children
                .push(self.node(&child, depth + 1, &child_path, remaining));
        }
        node
    }

    /// Whether the walk one level shallower would have read a child or left one unexamined.
    /// Read only at the depth bound, where the children are not walked: a leaf, or a node whose
    /// children are all offscreen within the scan allowance, is a complete read. The scan
    /// allowance and the `count > scan` rule are the same as the normal child loop, so the
    /// depth-bound answer does not depend on which side of the bound the node sits (#240 review).
    fn has_visible_children(&self, element: &IUIAutomationElement, remaining: u32) -> bool {
        // No provider call past the budget; a child left unexamined is a cut.
        if Instant::now() >= self.deadline {
            return true;
        }
        // SAFETY: reads the element's direct children; no state is changed.
        let Ok(children) = (unsafe { element.FindAll(TreeScope_Children, self.condition) }) else {
            return false;
        };
        let count = unsafe { children.Length() }.unwrap_or(0);
        let scan = children_to_scan(count, remaining);
        // Children beyond the allowance were not examined, whatever their visibility.
        if count > scan {
            return true;
        }
        // Each provider call can be slow; stop at the walk deadline like the child loop does,
        // and report the uncertainty as a cut rather than overrun the request timeout.
        for index in 0..scan {
            if Instant::now() >= self.deadline {
                return true;
            }
            if self.child_visible(&children, index) {
                return true;
            }
        }
        false
    }

    /// Whether one direct child would be emitted by the walk. A child that cannot be read or
    /// whose offscreen state cannot be read is treated like the loop treats it: unreadable is
    /// skipped, unknown visibility is kept.
    fn child_visible(&self, children: &IUIAutomationElementArray, index: i32) -> bool {
        let Ok(child) = (unsafe { children.GetElement(index) }) else {
            return false;
        };
        !unsafe { child.CurrentIsOffscreen() }.is_ok_and(|offscreen| offscreen.as_bool())
    }
}

/// How many direct children to inspect: the node budget plus a bounded allowance for offscreen or
/// unreadable children. Offscreen ones are skipped without consuming the node budget, so the
/// budget alone would not bound the provider calls one very wide node can cause.
fn children_to_scan(count: i32, remaining: u32) -> i32 {
    let budget = remaining
        .saturating_add(MAX_OFFSCREEN_SCAN)
        .min(i32::MAX as u32) as i32;
    count.clamp(0, budget)
}

fn node_from(element: &IUIAutomationElement, display: Option<RECT>) -> UiNode {
    let control_type = unsafe { element.CurrentControlType() }
        .map(|kind| kind.0)
        .ok();
    let (role, platform_role) = control_type
        .map(classify)
        .unwrap_or_else(|| (UiRole::Unknown, "Unknown".to_string()));
    let name = non_empty(bounded(
        &property(unsafe { element.CurrentName() }),
        MAX_NODE_NAME_CHARS,
    ));
    // A password field never exposes its value, even if its provider offers ValuePattern.
    let value = if role == UiRole::TextField && !is_password(element) {
        snapshot_value(element)
    } else {
        None
    };
    let bounds = display.and_then(|display| {
        unsafe { element.CurrentBoundingRectangle() }
            .ok()
            .and_then(|rect| normalize_rect(rect, display))
    });
    // The runtime id is the strongest identity, so the AutomationId is only read when it is
    // missing: an extra cross-process property read per node is not free on a large tree.
    let id = match runtime_id(element) {
        Some(runtime) => Some(NodeId(runtime)),
        None => stable_node_id(
            Some(property(unsafe { element.CurrentAutomationId() })),
            &platform_role,
            name.as_deref(),
        ),
    };
    UiNode {
        role,
        platform_role,
        name,
        value,
        bounds,
        focused: unsafe { element.CurrentHasKeyboardFocus() }
            .is_ok_and(|focused| focused.as_bool()),
        enabled: unsafe { element.CurrentIsEnabled() }.is_ok_and(|enabled| enabled.as_bool()),
        id,
        id_is_fallback: false,
        // Probed by the walk for interactive roles only; a node outside that set reports no
        // actions and no state because it was not probed.
        actions: Vec::new(),
        state: NodeState::default(),
        truncated: false,
        children: Vec::new(),
    }
}

/// Which semantic patterns one provider query run found, kept apart from COM so the mapping to
/// action codes is unit-testable.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct PatternSupport {
    invoke: bool,
    value: bool,
    /// The node takes text input (TextPattern). Advertised for `type`, which does not write
    /// through the pattern.
    text: bool,
    toggle: bool,
    select: bool,
    expand_collapse: bool,
    scroll: bool,
}

/// The short action set a pattern set advertises, in a stable order.
fn actions_for(support: PatternSupport) -> Vec<NodeActionKind> {
    let mut actions = Vec::new();
    if support.invoke {
        actions.push(NodeActionKind::Invoke);
    }
    if support.value {
        actions.push(NodeActionKind::Value);
    }
    if support.text {
        actions.push(NodeActionKind::Text);
    }
    if support.toggle {
        actions.push(NodeActionKind::Toggle);
    }
    if support.select {
        actions.push(NodeActionKind::Select);
    }
    if support.expand_collapse {
        // One pattern exposes both directions; which one applies is the later state read's job.
        actions.push(NodeActionKind::Expand);
        actions.push(NodeActionKind::Collapse);
    }
    if support.scroll {
        actions.push(NodeActionKind::Scroll);
    }
    actions
}

/// Whether this node is probed at all: interactive roles only, and only while the walk still has
/// budget. A skipped node keeps an empty action set and unknown state, which the caller must read
/// as unknown rather than "unsupported" or a default.
fn should_probe(role: UiRole, deadline: Instant) -> bool {
    role.is_interactive() && Instant::now() < deadline
}

/// The pattern a probe asks about, in the fixed order `actions_for` builds its set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PatternQuery {
    Invoke,
    Value,
    Text,
    Toggle,
    Select,
    ExpandCollapse,
    Scroll,
}

/// What one pattern query found. Only the fields belonging to the queried pattern are filled;
/// a failed state read stays `None`.
#[derive(Debug, Clone, Default, PartialEq)]
struct PatternFacts {
    present: bool,
    selected: Option<bool>,
    expanded: Option<ExpandedState>,
    toggled: Option<ToggleState>,
    value: Option<String>,
}

/// One bounded probe's answer: the action set and any readable state.
#[derive(Debug, Clone, Default, PartialEq)]
struct Probed {
    actions: Vec<NodeActionKind>,
    state: NodeState,
}

/// Ask one node's provider about its semantic patterns and their state. Only interactive roles
/// reach here, once per node per walk, inside the walk's own deadline; a query only reads the
/// element and cannot focus, click or change it. `None` means the deadline cut the probe short,
/// so the caller never mistakes an incomplete answer for the node's full set.
fn probe_node(element: &IUIAutomationElement, role: UiRole, deadline: Instant) -> Option<Probed> {
    probe_with(deadline, |pattern| {
        pattern_facts(element, pattern, role, deadline)
    })
}

/// Run the seven pattern queries in order. A step that reaches its deadline is a cut, never a
/// partial answer; `pattern_facts` applies the same check before every provider call.
fn probe_with(
    deadline: Instant,
    mut facts: impl FnMut(PatternQuery) -> Option<PatternFacts>,
) -> Option<Probed> {
    let mut support = PatternSupport::default();
    let mut state = NodeState::default();
    let mut step = |pattern: PatternQuery| {
        if Instant::now() >= deadline {
            return None;
        }
        facts(pattern)
    };
    support.invoke = step(PatternQuery::Invoke)?.present;
    let found = step(PatternQuery::Value)?;
    support.value = found.present;
    state.value = found.value;
    support.text = step(PatternQuery::Text)?.present;
    let found = step(PatternQuery::Toggle)?;
    support.toggle = found.present;
    state.toggled = found.toggled;
    let found = step(PatternQuery::Select)?;
    support.select = found.present;
    state.selected = found.selected;
    let found = step(PatternQuery::ExpandCollapse)?;
    support.expand_collapse = found.present;
    state.expanded = found.expanded;
    support.scroll = step(PatternQuery::Scroll)?.present;
    Some(Probed {
        actions: actions_for(support),
        state,
    })
}

/// Query one pattern and read the state it carries. A provider without the pattern returns an
/// error for that pattern only; nothing here invokes, focuses or writes. A text field's value
/// was already read once by the node reader, so the probe leaves it to the caller to reuse.
/// Each step performs up to three provider calls, so the deadline is checked before every one;
/// `None` means a call would start past the deadline and the caller must treat it as a cut.
fn pattern_facts(
    element: &IUIAutomationElement,
    pattern: PatternQuery,
    role: UiRole,
    deadline: Instant,
) -> Option<PatternFacts> {
    // SAFETY: each call reads the element's pattern or its state; no state is changed.
    match pattern {
        PatternQuery::Invoke => {
            ready(deadline)?;
            Some(PatternFacts {
                present: unsafe {
                    element.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)
                }
                .is_ok(),
                ..PatternFacts::default()
            })
        }
        PatternQuery::Text => {
            ready(deadline)?;
            Some(PatternFacts {
                present: unsafe {
                    element.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId)
                }
                .is_ok(),
                ..PatternFacts::default()
            })
        }
        PatternQuery::Value => {
            ready(deadline)?;
            let Ok(pattern) = (unsafe {
                element.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
            }) else {
                return Some(PatternFacts::default());
            };
            let mut facts = PatternFacts {
                present: true,
                ..PatternFacts::default()
            };
            if role != UiRole::TextField {
                // The same password guard as the node reader: a value that cannot be proven
                // safe never leaves the provider. `is_password` fails closed.
                ready(deadline)?;
                if is_password(element) {
                    return Some(facts);
                }
                ready(deadline)?;
                facts.value = value_of(&pattern);
            }
            Some(facts)
        }
        PatternQuery::Toggle => {
            ready(deadline)?;
            let Ok(pattern) = (unsafe {
                element.GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)
            }) else {
                return Some(PatternFacts::default());
            };
            ready(deadline)?;
            Some(PatternFacts {
                present: true,
                toggled: unsafe { pattern.CurrentToggleState() }
                    .ok()
                    .and_then(toggle_state),
                ..PatternFacts::default()
            })
        }
        PatternQuery::Select => {
            ready(deadline)?;
            let Ok(pattern) = (unsafe {
                element.GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(
                    UIA_SelectionItemPatternId,
                )
            }) else {
                return Some(PatternFacts::default());
            };
            ready(deadline)?;
            Some(PatternFacts {
                present: true,
                selected: unsafe { pattern.CurrentIsSelected() }
                    .ok()
                    .map(|selected| selected.as_bool()),
                ..PatternFacts::default()
            })
        }
        PatternQuery::ExpandCollapse => {
            ready(deadline)?;
            let Ok(pattern) = (unsafe {
                element.GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(
                    UIA_ExpandCollapsePatternId,
                )
            }) else {
                return Some(PatternFacts::default());
            };
            ready(deadline)?;
            Some(PatternFacts {
                present: true,
                expanded: unsafe { pattern.CurrentExpandCollapseState() }
                    .ok()
                    .and_then(expand_state),
                ..PatternFacts::default()
            })
        }
        PatternQuery::Scroll => {
            ready(deadline)?;
            Some(PatternFacts {
                present: unsafe {
                    element.GetCurrentPatternAs::<IUIAutomationScrollPattern>(UIA_ScrollPatternId)
                }
                .is_ok(),
                ..PatternFacts::default()
            })
        }
    }
}

/// Proceed only while the budget allows another provider call.
fn ready(deadline: Instant) -> Option<()> {
    (Instant::now() < deadline).then_some(())
}

/// Map UI Automation's expansion state; an id outside the known set is unknown.
fn expand_state(state: UiaExpandCollapseState) -> Option<ExpandedState> {
    match state.0 {
        id if id == ExpandCollapseState_Expanded.0 => Some(ExpandedState::Expanded),
        id if id == ExpandCollapseState_Collapsed.0 => Some(ExpandedState::Collapsed),
        id if id == ExpandCollapseState_PartiallyExpanded.0 => {
            Some(ExpandedState::PartiallyExpanded)
        }
        id if id == ExpandCollapseState_LeafNode.0 => Some(ExpandedState::Leaf),
        _ => None,
    }
}

/// Map UI Automation's toggle state; an id outside the known set is unknown.
fn toggle_state(state: UiaToggleState) -> Option<ToggleState> {
    match state.0 {
        id if id == ToggleState_On.0 => Some(ToggleState::On),
        id if id == ToggleState_Off.0 => Some(ToggleState::Off),
        id if id == ToggleState_Indeterminate.0 => Some(ToggleState::Indeterminate),
        _ => None,
    }
}

/// The element's fallback platform identity when UIA reports no `RuntimeId`: an `AutomationId`
/// plus role and accessible name. No usable value leaves the node unaddressable (the walk
/// assigns a marked positional fallback). The id is capped like the name, so a provider cannot
/// inflate every identity string with one huge value.
fn stable_node_id(
    automation_id: Option<String>,
    platform_role: &str,
    name: Option<&str>,
) -> Option<NodeId> {
    let automation = non_empty(bounded(
        automation_id.as_deref().unwrap_or_default(),
        MAX_ID_CHARS,
    ))?;
    Some(NodeId(format!(
        "uia-auto:{automation}|{platform_role}|{}",
        name.unwrap_or_default()
    )))
}

/// The element's UI Automation `RuntimeId`, encoded as dotted integers. The returned array is
/// owned by the caller and freed here; a provider that does not implement it yields `None`.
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
    (!parts.is_empty()).then(|| format!("uia-rt:{}", parts.join(".")))
}

/// Fill one node's reference id. A stable id is kept only if no earlier node claimed it; otherwise
/// (or with no stable id at all) the node gets this read's position and is marked fallback, which
/// a `desktop.read` must refuse rather than map by position.
fn assign_identity(node: &mut UiNode, path: &str, used: &mut HashSet<String>) {
    match node.id.as_ref() {
        Some(id) if used.insert(id.0.clone()) => {}
        _ => {
            node.id = Some(NodeId(format!("position:{path}")));
            node.id_is_fallback = true;
        }
    }
}

/// Map a UIA control type to the shared role and keep the platform's own name.
fn classify(control_type: i32) -> (UiRole, String) {
    match role_name(control_type) {
        Some((role, name)) => (role, name.to_string()),
        None => (UiRole::Unknown, format!("UIA {control_type}")),
    }
}

fn role_name(control_type: i32) -> Option<(UiRole, &'static str)> {
    Some(match control_type {
        id if id == UIA_WindowControlTypeId.0 => (UiRole::Window, "Window"),
        id if id == UIA_ButtonControlTypeId.0 => (UiRole::Button, "Button"),
        id if id == UIA_SplitButtonControlTypeId.0 => (UiRole::Button, "SplitButton"),
        id if id == UIA_EditControlTypeId.0 => (UiRole::TextField, "Edit"),
        id if id == UIA_TextControlTypeId.0 => (UiRole::StaticText, "Text"),
        id if id == UIA_ToolTipControlTypeId.0 => (UiRole::StaticText, "ToolTip"),
        id if id == UIA_HyperlinkControlTypeId.0 => (UiRole::Link, "Hyperlink"),
        id if id == UIA_ListControlTypeId.0 => (UiRole::List, "List"),
        id if id == UIA_TreeControlTypeId.0 => (UiRole::List, "Tree"),
        id if id == UIA_TableControlTypeId.0 => (UiRole::List, "Table"),
        id if id == UIA_DataGridControlTypeId.0 => (UiRole::List, "DataGrid"),
        id if id == UIA_ListItemControlTypeId.0 => (UiRole::ListItem, "ListItem"),
        id if id == UIA_DataItemControlTypeId.0 => (UiRole::ListItem, "DataItem"),
        id if id == UIA_TreeItemControlTypeId.0 => (UiRole::ListItem, "TreeItem"),
        id if id == UIA_TabItemControlTypeId.0 => (UiRole::ListItem, "TabItem"),
        id if id == UIA_MenuControlTypeId.0 => (UiRole::Menu, "Menu"),
        id if id == UIA_MenuBarControlTypeId.0 => (UiRole::Menu, "MenuBar"),
        id if id == UIA_MenuItemControlTypeId.0 => (UiRole::MenuItem, "MenuItem"),
        id if id == UIA_CheckBoxControlTypeId.0 => (UiRole::CheckBox, "CheckBox"),
        id if id == UIA_RadioButtonControlTypeId.0 => (UiRole::RadioButton, "RadioButton"),
        id if id == UIA_ComboBoxControlTypeId.0 => (UiRole::ComboBox, "ComboBox"),
        id if id == UIA_ImageControlTypeId.0 => (UiRole::Image, "Image"),
        id if id == UIA_GroupControlTypeId.0 => (UiRole::Group, "Group"),
        id if id == UIA_PaneControlTypeId.0 => (UiRole::Group, "Pane"),
        id if id == UIA_CustomControlTypeId.0 => (UiRole::Group, "Custom"),
        id if id == UIA_TabControlTypeId.0 => (UiRole::Group, "Tab"),
        id if id == UIA_ToolBarControlTypeId.0 => (UiRole::Group, "ToolBar"),
        id if id == UIA_DocumentControlTypeId.0 => (UiRole::Document, "Document"),
        _ => return None,
    })
}

/// Keep at most `max_chars` characters. Names and values go to a model eventually, so the cap
/// counts characters, not UTF-8 bytes.
fn bounded(text: &str, max_chars: usize) -> String {
    text.trim().chars().take(max_chars).collect()
}

/// Bound without normalizing: an action's re-read is compared byte-for-byte with the requested
/// value, so trimming it would both hide a stored value and break a whitespace-only one.
fn bounded_verbatim(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

fn non_empty(text: String) -> Option<String> {
    (!text.is_empty()).then_some(text)
}

/// Element bounds as fractions of the display, clamped so an element that straddles or leaves the
/// monitor cannot report coordinates outside 0..=1.
fn normalize_rect(rect: RECT, display: RECT) -> Option<Rect> {
    let width = f64::from(display.right - display.left);
    let height = f64::from(display.bottom - display.top);
    if width <= 0.0 || height <= 0.0 {
        return None;
    }
    // A provider that does not implement the bounding rectangle returns an empty rect. Reporting
    // it as a real position would make an unknown location look like the monitor's corner.
    if rect.right <= rect.left || rect.bottom <= rect.top {
        return None;
    }
    let left = rect.left.clamp(display.left, display.right);
    let top = rect.top.clamp(display.top, display.bottom);
    let right = rect.right.clamp(display.left, display.right);
    let bottom = rect.bottom.clamp(display.top, display.bottom);
    Some(Rect {
        x: f64::from(left - display.left) / width,
        y: f64::from(top - display.top) / height,
        width: (f64::from(right - left) / width).max(0.0),
        height: (f64::from(bottom - top) / height).max(0.0),
    })
}

fn read_value(element: &IUIAutomationElement) -> String {
    try_read_value(element).unwrap_or_default()
}

/// The value a snapshot records for a text field. A background action compares its expectation
/// through this same function, so both sides see one bounded, trimmed read.
fn snapshot_value(element: &IUIAutomationElement) -> Option<String> {
    non_empty(bounded(&read_value(element), MAX_NODE_VALUE_CHARS))
}

/// The value a snapshot records for a non-text role: ValuePattern only, byte-for-byte, bounded.
/// The expectation compares through this same path.
fn pattern_value(element: &IUIAutomationElement) -> Option<String> {
    // SAFETY: pattern read on a live element; no state is changed.
    let pattern =
        unsafe { element.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId) }
            .ok()?;
    value_of(&pattern)
}

fn value_of(pattern: &IUIAutomationValuePattern) -> Option<String> {
    // SAFETY: state read on a live element; no state is changed.
    unsafe { pattern.CurrentValue() }
        .ok()
        .map(|value| bounded_verbatim(&value.to_string(), MAX_ACTION_VALUE_CHARS))
}

/// The value through ValuePattern, or the document text through TextPattern. `None` only when
/// neither pattern answers, so an empty field is `Some("")` rather than unknown.
fn try_read_value(element: &IUIAutomationElement) -> Option<String> {
    try_read_value_capped(element, MAX_VALUE_CHARS)
}

/// [`try_read_value`] with the TextPattern fallback capped at `chars`. The paste consumption
/// check passes a larger cap: a document can hold the pasted text far past the model-facing
/// value window, and this read never reaches the model.
fn try_read_value_capped(element: &IUIAutomationElement, chars: usize) -> Option<String> {
    // SAFETY: reads the Edit's value; the address bar exposes it through ValuePattern.
    if let Ok(pattern) =
        unsafe { element.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId) }
        && let Ok(value) = unsafe { pattern.CurrentValue() }
    {
        return Some(value.to_string());
    }
    // SAFETY: fallback for providers that expose text but not a value.
    if let Ok(pattern) =
        unsafe { element.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId) }
        && let Ok(range) = unsafe { pattern.DocumentRange() }
        && let Ok(text) = unsafe { range.GetText(i32::try_from(chars).unwrap_or(i32::MAX)) }
    {
        return Some(text.to_string());
    }
    None
}

fn property(value: windows::core::Result<windows::core::BSTR>) -> String {
    value.map(|value| value.to_string()).unwrap_or_default()
}

/// Whether `element` belongs to the process `pid`. A UWP app's element can report
/// `ApplicationFrameHost.exe` as its process, so the element's window is resolved the same way
/// `focused_app` resolves the foreground window; a property read that fails is a mismatch.
fn belongs_to(element: &IUIAutomationElement, pid: u32) -> bool {
    // SAFETY: reads a property of a live element; no state is changed.
    let element_pid = unsafe { element.CurrentProcessId() }
        .ok()
        .and_then(|element_pid| u32::try_from(element_pid).ok());
    if element_pid == Some(pid) {
        return true;
    }
    // SAFETY: reads a property of a live element; no state is changed.
    let Ok(window) = (unsafe { element.CurrentNativeWindowHandle() }) else {
        return false;
    };
    crate::process::window_app(window).0 == pid
}

/// The most window handles an ownership walk crosses. Real trees are a handful deep; the cap
/// only bounds a provider that misreports its parents, and the caller's timeout bounds the rest.
const MAX_OWNER_WALK: usize = 30;

/// Whether the element sits inside the clicked top-level window even though its process is
/// another one: embedded web content (WebView2, CEF) is implemented by a helper process whose
/// elements chain up to the host app's window. The nearest ancestor with a window handle roots
/// to the clicked window for that content and to an overlay's own window for a foreign app, so
/// the comparison accepts the former and still refuses the latter (#164).
fn inside_window(
    automation: &IUIAutomation,
    element: &IUIAutomationElement,
    window: isize,
) -> bool {
    let clicked = HWND(window as *mut _);
    if clicked.0.is_null() {
        return false;
    }
    // SAFETY: a live client; the walker is owned by it.
    let Ok(walker) = (unsafe { automation.ControlViewWalker() }) else {
        return false;
    };
    // The element itself first: its own handle may be the helper's child window of the clicked
    // one, which the pid check above rejected only because it resolves to the helper.
    let mut current = element.clone();
    for _ in 0..MAX_OWNER_WALK {
        // SAFETY: reads a property of a live element; no state is changed.
        if let Ok(handle) = (unsafe { current.CurrentNativeWindowHandle() })
            && !handle.0.is_null()
        {
            // SAFETY: a live window handle; a closed one only fails the call.
            return unsafe { GetAncestor(handle, GA_ROOT) } == clicked;
        }
        // SAFETY: a live element and walker; an unavailable parent is an error, not a crash.
        match unsafe { walker.GetParentElement(&current) } {
            Ok(parent) => current = parent,
            Err(_) => return false,
        }
    }
    false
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

/// The boolean a text range attribute holds, or `None` when it is unavailable or not a boolean.
fn text_attribute_bool(value: &VARIANT) -> Option<bool> {
    // SAFETY: reads a live variant's tag; no ownership is taken.
    let inner = unsafe { &value.Anonymous.Anonymous };
    if inner.vt != VT_BOOL {
        return None;
    }
    // SAFETY: the tag above says the active member is `boolVal`.
    Some(unsafe { inner.Anonymous.boolVal }.0 != 0)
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
    use driver::OsDriver;

    #[test]
    fn only_stable_identities_are_addressable() {
        assert_eq!(identity_kind("uia-rt:42.7.1"), Some(true));
        assert_eq!(identity_kind("uia-auto:Save|Button|Save"), Some(false));
        // A positional fallback names a tree shape, never an element.
        assert_eq!(identity_kind("position:r/1"), None);
        assert_eq!(identity_kind(""), None);
    }

    #[test]
    fn an_action_walk_stops_before_the_request_times_out() {
        // The walk reports a truncated search inside the caller's deadline instead of letting
        // the request expire with no answer.
        assert!(NODE_ACTION_WALK_BUDGET < NODE_ACTION_TIMEOUT);
        assert!(NODE_ACTION_WALK_BUDGET >= Duration::from_secs(1));
    }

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

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT {
            left,
            top,
            right,
            bottom,
        }
    }

    #[test]
    fn maps_common_control_types_to_roles() {
        assert_eq!(classify(UIA_WindowControlTypeId.0).0, UiRole::Window);
        assert_eq!(
            classify(UIA_EditControlTypeId.0),
            (UiRole::TextField, "Edit".to_string())
        );
        assert_eq!(classify(UIA_SplitButtonControlTypeId.0).0, UiRole::Button);
        assert_eq!(
            classify(UIA_RadioButtonControlTypeId.0),
            (UiRole::RadioButton, "RadioButton".to_string())
        );
        assert_eq!(
            classify(UIA_ComboBoxControlTypeId.0),
            (UiRole::ComboBox, "ComboBox".to_string())
        );
        assert_eq!(classify(UIA_PaneControlTypeId.0).0, UiRole::Group);
        assert_eq!(
            classify(UIA_TabControlTypeId.0),
            (UiRole::Group, "Tab".to_string())
        );
        assert_eq!(
            classify(UIA_TabItemControlTypeId.0),
            (UiRole::ListItem, "TabItem".to_string())
        );
        let (role, platform) = classify(31_337);
        assert_eq!(role, UiRole::Unknown);
        assert_eq!(platform, "UIA 31337");
    }

    #[test]
    fn caps_node_text_by_characters() {
        assert_eq!(bounded("  hello  ", MAX_NODE_NAME_CHARS), "hello");
        let long = "中".repeat(MAX_NODE_NAME_CHARS + 50);
        assert_eq!(
            bounded(&long, MAX_NODE_NAME_CHARS).chars().count(),
            MAX_NODE_NAME_CHARS
        );
        assert_eq!(non_empty(String::new()), None);
        assert_eq!(non_empty("x".to_string()), Some("x".to_string()));
    }

    #[test]
    fn normalizes_and_clamps_element_bounds() {
        let display = rect(0, 0, 1920, 1080);
        assert_eq!(
            normalize_rect(rect(960, 540, 1440, 810), display),
            Some(Rect {
                x: 0.5,
                y: 0.5,
                width: 0.25,
                height: 0.25,
            })
        );
        // A monitor left of the primary uses negative virtual coordinates.
        let left_monitor = rect(-1920, 0, 0, 1080);
        assert_eq!(
            normalize_rect(rect(-960, 540, 0, 1080), left_monitor),
            Some(Rect {
                x: 0.5,
                y: 0.5,
                width: 0.5,
                height: 0.5,
            })
        );
        // An element entirely outside the display does not produce negative coordinates.
        assert_eq!(
            normalize_rect(rect(-100, 10, -10, 20), display),
            Some(Rect {
                x: 0.0,
                y: 10.0 / 1080.0,
                width: 0.0,
                height: 10.0 / 1080.0,
            })
        );
        // An empty rect means the provider did not report a location.
        assert_eq!(normalize_rect(rect(0, 0, 0, 0), left_monitor), None);
        assert_eq!(normalize_rect(rect(10, 10, 10, 20), display), None);
        assert_eq!(normalize_rect(rect(0, 0, 100, 100), rect(0, 0, 0, 0)), None);
    }

    #[test]
    fn counts_caret_lines_across_terminator_styles() {
        assert_eq!(line_number(""), 1);
        assert_eq!(line_number("one"), 1);
        assert_eq!(line_number("one\n"), 2);
        assert_eq!(line_number("one\n\ntwo"), 3);
        assert_eq!(line_number("one\r\ntwo"), 2);
        assert_eq!(line_number("one\rtwo"), 2);
        assert_eq!(line_number("one\r\ntwo\r\n"), 3);
        assert_eq!(line_number("one\r\rtwo"), 3);
        assert_eq!(line_number("one\n\rtwo"), 3);
    }

    #[test]
    fn the_line_window_drops_the_terminator_and_caps_characters() {
        assert_eq!(
            line_window("hello\r\n", 10),
            (Some("hello".to_string()), false)
        );
        assert_eq!(line_window("\r\n", 10), (None, false));
        assert_eq!(
            line_window("abcdefghij", 4),
            (Some("abcd".to_string()), true)
        );
        // A line exactly at the cap with its terminator is not truncated.
        assert_eq!(
            line_window("abcd\r\n", 4),
            (Some("abcd".to_string()), false)
        );
        let long = "中".repeat(400);
        let (text, truncated) = line_window(&long, 300);
        assert!(truncated);
        assert_eq!(text.unwrap().chars().count(), 300);
    }

    #[test]
    fn find_replace_and_line_number_fields_are_not_editors() {
        assert!(is_dialog_field("", "Find what"));
        assert!(is_dialog_field("ReplaceEdit", ""));
        assert!(is_dialog_field("GoToLineTextBox", ""));
        assert!(is_dialog_field("", "行号"));
        assert!(!is_dialog_field("TextEditor", "Notepad"));
        assert!(!is_dialog_field("15", ""));
    }

    #[test]
    fn caret_truncation_is_measured_in_utf16_units() {
        // 40,000 astral characters are 80,000 UTF-16 units but only 40,000 characters; a
        // character-count guard would accept a prefix the provider truncated at 65,537 units.
        let astral = "😀".repeat(40_000);
        assert_eq!(astral.chars().count(), 40_000);
        assert!(beyond_unit_cap(&astral, MAX_CARET_COLUMN_CHARS));
        // A prefix read whole, including one exactly at the cap, is not flagged.
        assert!(!beyond_unit_cap(
            &"a".repeat(MAX_CARET_COLUMN_CHARS),
            MAX_CARET_COLUMN_CHARS
        ));
        assert!(beyond_unit_cap(
            &"a".repeat(MAX_CARET_COLUMN_CHARS + 1),
            MAX_CARET_COLUMN_CHARS
        ));
        assert!(!beyond_unit_cap("short", MAX_CARET_COLUMN_CHARS));
    }

    #[test]
    fn clamps_tree_limits() {
        assert_eq!(tree_limits(&UiTreeRequest::default()), (12, 2_000));
        assert_eq!(
            tree_limits(&UiTreeRequest {
                max_depth: 100,
                max_nodes: 0,
                ..UiTreeRequest::default()
            }),
            (MAX_TREE_DEPTH, 1)
        );
        assert_eq!(
            tree_limits(&UiTreeRequest {
                max_depth: 0,
                max_nodes: u32::MAX,
                ..UiTreeRequest::default()
            }),
            (0, MAX_TREE_NODES)
        );
    }

    #[test]
    fn patterns_map_to_the_short_action_codes() {
        assert_eq!(actions_for(PatternSupport::default()), Vec::new());
        assert_eq!(
            actions_for(PatternSupport {
                toggle: true,
                ..PatternSupport::default()
            }),
            vec![NodeActionKind::Toggle]
        );
        assert_eq!(
            actions_for(PatternSupport {
                invoke: true,
                value: true,
                text: true,
                toggle: true,
                select: true,
                expand_collapse: true,
                scroll: true,
            }),
            vec![
                NodeActionKind::Invoke,
                NodeActionKind::Value,
                NodeActionKind::Text,
                NodeActionKind::Toggle,
                NodeActionKind::Select,
                NodeActionKind::Expand,
                NodeActionKind::Collapse,
                NodeActionKind::Scroll,
            ],
            "one expand/collapse pattern advertises both directions"
        );
    }

    #[test]
    fn only_interactive_roles_are_probed() {
        for role in [
            UiRole::Button,
            UiRole::TextField,
            UiRole::Link,
            UiRole::List,
            UiRole::ListItem,
            UiRole::Menu,
            UiRole::MenuItem,
            UiRole::CheckBox,
            UiRole::RadioButton,
            UiRole::ComboBox,
            UiRole::Document,
        ] {
            assert!(role.is_interactive(), "{role:?} is interactive");
        }
        for role in [
            UiRole::Window,
            UiRole::StaticText,
            UiRole::Image,
            UiRole::Group,
            UiRole::Unknown,
        ] {
            assert!(!role.is_interactive(), "{role:?} is not probed");
        }
    }

    #[test]
    fn a_checked_control_is_the_one_whose_actions_advertise_typing() {
        // A text field advertises both writes: the pattern one (`value`) and the input one.
        let field = actions_for(PatternSupport {
            value: true,
            text: true,
            ..PatternSupport::default()
        });
        assert_eq!(field, vec![NodeActionKind::Value, NodeActionKind::Text]);
        assert_eq!(
            NodeActionKind::Text.verb().map(|verb| verb.as_str()),
            Some("type")
        );
    }

    #[test]
    fn the_foreground_rule_only_restores_tweakies_own_panel() {
        let bound = HWND(7 as *mut core::ffi::c_void);
        let panel = HWND(9 as *mut core::ffi::c_void);
        assert_eq!(
            typing_foreground(bound, 42, bound, 5),
            TypingForeground::Bound
        );
        assert_eq!(
            typing_foreground(panel, 5, bound, 5),
            TypingForeground::OwnPanel
        );
        assert_eq!(
            typing_foreground(panel, 43, bound, 5),
            TypingForeground::Elsewhere
        );
        assert_eq!(
            typing_foreground(HWND(std::ptr::null_mut()), 0, bound, 5),
            TypingForeground::None
        );
    }

    #[test]
    fn recent_input_in_the_target_pauses_typing_but_the_panel_click_does_not() {
        assert!(typing_paused(
            TypingForeground::Bound,
            Ok(Some(Duration::from_millis(10)))
        ));
        assert!(!typing_paused(
            TypingForeground::Bound,
            Ok(Some(Duration::from_secs(2)))
        ));
        // The confirmation click is the newest input and leaves the panel in front; it must not
        // refuse the action it authorized.
        assert!(!typing_paused(
            TypingForeground::OwnPanel,
            Ok(Some(Duration::from_millis(10)))
        ));
        // An unreadable idle time is no signal, like the content write's guard.
        assert!(!typing_paused(TypingForeground::Bound, Ok(None)));
    }

    #[test]
    fn probing_stops_at_the_walk_deadline_and_skips_non_interactive_roles() {
        let now = Instant::now();
        assert!(should_probe(UiRole::Button, now + Duration::from_secs(1)));
        assert!(!should_probe(
            UiRole::StaticText,
            now + Duration::from_secs(1)
        ));
        assert!(
            !should_probe(UiRole::Button, now),
            "a node reached with no budget left is unprobed, not unsupported"
        );
    }

    #[test]
    fn a_probe_with_no_budget_left_queries_nothing_and_reports_a_cut() {
        let outcome = probe_with(Instant::now(), |_| panic!("no query past the deadline"));
        assert!(outcome.is_none(), "a cut is not an empty action set");
    }

    #[test]
    fn a_probe_that_crosses_the_deadline_reports_a_cut_not_a_partial_set() {
        let deadline = Instant::now() + Duration::from_millis(20);
        let mut queries = Vec::new();
        let outcome = probe_with(deadline, |pattern| {
            queries.push(pattern);
            if queries.len() == 1 {
                std::thread::sleep(Duration::from_millis(50));
            }
            Some(PatternFacts {
                present: true,
                ..PatternFacts::default()
            })
        });
        assert!(outcome.is_none(), "a partial answer must not be a set");
        assert_eq!(queries, vec![PatternQuery::Invoke]);
    }

    #[test]
    fn a_step_that_runs_out_of_budget_inside_it_is_a_cut_not_a_partial_set() {
        let mut queries = Vec::new();
        let outcome = probe_with(Instant::now() + Duration::from_secs(1), |pattern| {
            queries.push(pattern);
            None
        });
        assert!(outcome.is_none());
        assert_eq!(queries, vec![PatternQuery::Invoke]);
    }

    #[test]
    fn a_probe_inside_its_deadline_returns_the_full_set_and_its_state() {
        let outcome = probe_with(Instant::now() + Duration::from_secs(1), |_| {
            Some(PatternFacts {
                present: true,
                selected: Some(true),
                expanded: Some(ExpandedState::Collapsed),
                toggled: Some(ToggleState::On),
                value: Some("v".into()),
            })
        });
        let probed = outcome.expect("a probe inside its deadline");
        assert_eq!(
            probed.actions,
            vec![
                NodeActionKind::Invoke,
                NodeActionKind::Value,
                NodeActionKind::Text,
                NodeActionKind::Toggle,
                NodeActionKind::Select,
                NodeActionKind::Expand,
                NodeActionKind::Collapse,
                NodeActionKind::Scroll,
            ]
        );
        assert_eq!(
            probed.state,
            NodeState {
                selected: Some(true),
                expanded: Some(ExpandedState::Collapsed),
                toggled: Some(ToggleState::On),
                value: Some("v".into()),
            }
        );
    }

    #[test]
    fn a_fresh_node_state_is_unknown_not_a_default() {
        let state = NodeState::default();
        assert_eq!(state.selected, None);
        assert_eq!(state.expanded, None);
        assert_eq!(state.toggled, None);
        assert_eq!(state.value, None, "an empty value is unknown, not a read");
    }

    #[test]
    fn uia_state_values_map_and_an_unknown_id_stays_unknown() {
        assert_eq!(
            expand_state(UiaExpandCollapseState(ExpandCollapseState_Expanded.0)),
            Some(ExpandedState::Expanded)
        );
        assert_eq!(
            expand_state(UiaExpandCollapseState(ExpandCollapseState_Collapsed.0)),
            Some(ExpandedState::Collapsed)
        );
        assert_eq!(
            expand_state(UiaExpandCollapseState(
                ExpandCollapseState_PartiallyExpanded.0
            )),
            Some(ExpandedState::PartiallyExpanded)
        );
        assert_eq!(
            expand_state(UiaExpandCollapseState(ExpandCollapseState_LeafNode.0)),
            Some(ExpandedState::Leaf)
        );
        assert_eq!(expand_state(UiaExpandCollapseState(99)), None);
        assert_eq!(
            toggle_state(UiaToggleState(ToggleState_On.0)),
            Some(ToggleState::On)
        );
        assert_eq!(
            toggle_state(UiaToggleState(ToggleState_Off.0)),
            Some(ToggleState::Off)
        );
        assert_eq!(
            toggle_state(UiaToggleState(ToggleState_Indeterminate.0)),
            Some(ToggleState::Indeterminate)
        );
        assert_eq!(toggle_state(UiaToggleState(99)), None);
    }

    #[test]
    fn bounds_the_children_inspected_per_node() {
        assert_eq!(children_to_scan(10_000, 4_000), 4_256);
        assert_eq!(children_to_scan(10, 3), 10);
        assert_eq!(children_to_scan(0, 3), 0);
        assert_eq!(children_to_scan(-1, 3), 0);
        assert!(UI_TREE_WALK_BUDGET < UI_TREE_TIMEOUT);
    }

    fn count_nodes(node: &UiNode) -> usize {
        1 + node.children.iter().map(count_nodes).sum::<usize>()
    }

    #[test]
    fn click_labels_keep_role_and_a_clipped_name() {
        assert_eq!(
            element_label(Some("Button".into()), "Next".into()).as_deref(),
            Some("Button \"Next\"")
        );
        assert_eq!(
            element_label(Some("Edit".into()), String::new()).as_deref(),
            Some("Edit")
        );
        assert_eq!(
            element_label(None, "Save".into()).as_deref(),
            Some("\"Save\"")
        );
        assert_eq!(element_label(None, "   ".into()), None);
        let long = "x".repeat(100);
        let label = element_label(Some("Text".into()), long).unwrap();
        assert_eq!(label.chars().count(), "Text \"\"".len() + 81);
        assert!(label.contains('…'));
    }

    #[test]
    fn stable_node_id_uses_a_bounded_automation_id_and_rejects_an_empty_one() {
        assert_eq!(
            stable_node_id(Some("Save".into()), "Button", Some("Save")),
            Some(NodeId("uia-auto:Save|Button|Save".into()))
        );
        assert_eq!(stable_node_id(Some("  ".into()), "Group", None), None);
        assert_eq!(stable_node_id(None, "Group", None), None);
        let long = "x".repeat(MAX_ID_CHARS + 50);
        let id = stable_node_id(Some(long), "Button", None).expect("bounded id");
        // Only the automation id is capped; the role and name are already bounded by the walk.
        assert_eq!(
            id.0.chars().count(),
            "uia-auto:|Button|".len() + MAX_ID_CHARS
        );
    }

    #[test]
    fn fallback_identity_is_marked_and_duplicates_do_not_collide() {
        let mut used = HashSet::new();
        let mut first = UiNode {
            id: Some(NodeId("uia-rt:7.1".into())),
            ..UiNode::default()
        };
        assign_identity(&mut first, "r", &mut used);
        assert_eq!(first.id, Some(NodeId("uia-rt:7.1".into())));
        assert!(!first.id_is_fallback);

        let mut duplicate = UiNode {
            id: Some(NodeId("uia-rt:7.1".into())),
            ..UiNode::default()
        };
        assign_identity(&mut duplicate, "r/0", &mut used);
        assert_eq!(duplicate.id, Some(NodeId("position:r/0".into())));
        assert!(duplicate.id_is_fallback);

        let mut unidentified = UiNode::default();
        assign_identity(&mut unidentified, "r/1", &mut used);
        assert_eq!(unidentified.id, Some(NodeId("position:r/1".into())));
        assert!(unidentified.id_is_fallback);
    }

    #[test]
    #[ignore = "needs an interactive desktop with a foreground window"]
    fn ui_tree_live() {
        let driver = crate::WindowsDriver::new();
        // The default policy denies everything; a manual probe opts in to the app it is looking at.
        if let Some(id) = driver.focused_app().ok().and_then(|app| app.id) {
            driver.set_allowed_apps(vec![id]);
        }
        let tree = driver.ui_tree(&UiTreeRequest::default()).expect("ui tree");
        let count = count_nodes(&tree);
        let (stable, fallback) = identity_counts(&tree);
        println!(
            "ui_tree: {count} nodes, root {:?}/{}; {stable} stable ids, {fallback} fallbacks",
            tree.role, tree.platform_role
        );
        assert!(
            count > 1,
            "the foreground window should expose at least one child, got {count} nodes"
        );
        assert!(!tree.children.is_empty());
        assert_ne!(tree.platform_role, "Unknown");
        assert!(tree.id.is_some(), "every walked node gets an id");
        assert!(stable > 0, "a real accessibility tree exposes stable ids");
    }

    fn identity_counts(node: &UiNode) -> (usize, usize) {
        let own = usize::from(!node.id_is_fallback);
        node.children.iter().fold(
            (own, usize::from(node.id_is_fallback)),
            |(stable, fallback), child| {
                let (child_stable, child_fallback) = identity_counts(child);
                (stable + child_stable, fallback + child_fallback)
            },
        )
    }

    #[test]
    #[ignore = "needs an interactive desktop with a text selection"]
    fn selected_text_live() {
        let driver = crate::WindowsDriver::new();
        println!("{:?}", driver.selected_text(None));
        assert!(driver.selected_text(None).is_ok());
    }

    #[test]
    #[ignore = "needs an interactive desktop with the caret in a text control"]
    fn text_caret_live() {
        let driver = crate::WindowsDriver::new();
        // The default capture policy is default-deny, so allowing only the focused app is what
        // the manual probe needs. An unbound read is also refused by design, so bind it to that
        // app's pid the way the Notepad adapter does; otherwise this probe could not run the
        // caret path at all.
        let Some(app) = driver.focused_app().ok() else {
            eprintln!("no foreground app; nothing to probe");
            return;
        };
        let (Some(pid), Some(id)) = (app.pid, app.id.clone()) else {
            eprintln!("the foreground app has no pid or identity; nothing to probe");
            return;
        };
        driver.policy.set(vec![id]);
        let request = CaretRequest {
            expected_pid: Some(pid),
            ..CaretRequest::default()
        };
        let caret = driver.text_caret(&request).expect("text caret");
        println!("pid {pid} -> {caret:?}");
        assert!(
            caret.is_none_or(|caret| {
                caret.line.is_some() || caret.column.is_some() || caret.line_text.is_some()
            }),
            "a focused text control should report at least one caret field"
        );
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

    /// The captured window's document is read from the window, not from the keyboard focus, so it
    /// works while another window (the panel or the test console) is frontmost. Prints counts only.
    #[test]
    #[ignore = "needs a supported browser window; set TWEAKIE_TEST_BROWSER_PID or focus one"]
    fn document_text_live() {
        let driver = crate::WindowsDriver::new();
        let pid = std::env::var("TWEAKIE_TEST_BROWSER_PID")
            .ok()
            .and_then(|pid| pid.parse().ok())
            .or_else(|| driver.focused_app().ok().and_then(|app| app.pid));
        let Some(pid) = pid else {
            return;
        };
        let Some(path) = crate::process::exe_path(pid) else {
            return;
        };
        driver.set_allowed_apps(vec![path.to_string_lossy().into_owned()]);
        let window = crate::process::window_for_process(pid).expect("a visible window for the pid");
        let started_at = driver
            .process_identity(pid)
            .ok()
            .flatten()
            .and_then(|identity| identity.started_at);
        let foreground = driver.focused_app().ok().and_then(|app| app.pid);
        println!("browser pid {pid}, foreground pid {foreground:?}");
        let request = DocumentTextRequest {
            expected_pid: pid,
            expected_window: Some(driver::WindowId(window.0 as usize as u64)),
            expected_started_at: started_at,
            max_chars: 4_096,
            from_end: false,
            time_limit: None,
        };
        let text = driver
            .uia
            .document_text(request, window.0 as isize)
            .expect("browser text");
        let Some(text) = text else {
            panic!("the browser window should be bound and readable");
        };
        println!(
            "pid {pid} -> mode {:?}, selection {} chars, document {} chars, truncated {}",
            text.mode,
            text.selection
                .as_ref()
                .map_or(0, |value| value.chars().count()),
            text.document
                .as_ref()
                .map_or(0, |value| value.chars().count()),
            text.document_truncated
        );
        assert_eq!(text.mode, DocumentTextMode::Text);
    }
}
