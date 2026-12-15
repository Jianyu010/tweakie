//! Accessibility (AX) reads: focused window title, AXDocument, selected text.
//! Port of the `AX` enum in `Sources/TweakieCore/Context/ContextCapture.swift`.
//!
//! AX calls are thread-safe; each reads from another process, so they get a short messaging
//! timeout instead of the 6 s default, so a hung app cannot stall capture.

use std::cmp::Ordering;
use std::collections::{HashSet, VecDeque};
use std::ffi::c_void;
use std::ptr::{self, NonNull};
use std::time::{Duration, Instant};

use driver::{
    DisplayId, DocumentText, DocumentTextMode, DocumentTextRequest, DriverError, NodeAction,
    NodeActionResult, NodeId, NodeObservation, NodeState, Permission, Platform, Rect, Result,
    UiNode, UiRole, UiTreeRequest,
};
use objc2_application_services::{AXError, AXIsProcessTrusted, AXUIElement, AXValue, AXValueType};
use objc2_core_foundation::{
    CFArray, CFBoolean, CFRetained, CFString, CFType, CFURL, CGPoint, CGRect, CGSize,
};
use objc2_core_graphics::{CGDirectDisplayID, CGDisplayBounds, CGError, CGGetDisplaysWithRect};

const MESSAGING_TIMEOUT_SECS: f32 = 1.0;

/// The whole walk's budget, matching the Windows UIA walk. Each element's attributes are
/// individually bounded, but without this a large or slow provider could still spend the node
/// budget one timeout at a time (#240 review).
const WALK_BUDGET: Duration = Duration::from_secs(8);

/// What the shared renderer prints per element. Reading more than this spends memory for text
/// the reader would drop anyway; a text area's AXValue can be the whole document (#240 review).
const MAX_NAME_CHARS: usize = 160;
const MAX_VALUE_CHARS: usize = 320;
/// A provider-supplied identifier is embedded in every node id; cap it like a name so one huge
/// value cannot inflate the whole tree's identity strings.
const MAX_ID_CHARS: usize = 160;

/// The subrole macOS gives a password field; its AXValue must never be read.
const SECURE_TEXT_FIELD_SUBROLE: &str = "AXSecureTextField";

/// The most characters one document-text read returns, matching the Windows UIA bound.
const MAX_DOCUMENT_CHARS: usize = 65_536;
/// The web-area text walk's bounds; a huge or slow page yields a partial text, never a stall.
const MAX_DOCUMENT_DEPTH: u32 = 16;
const MAX_DOCUMENT_NODES: u32 = 4_000;
const DOCUMENT_WALK_BUDGET: Duration = Duration::from_secs(8);

pub fn trusted() -> bool {
    // SAFETY: no arguments; reads this process's TCC state.
    unsafe { AXIsProcessTrusted() }
}

pub fn application(pid: i32) -> CFRetained<AXUIElement> {
    // SAFETY: any pid is accepted; a dead pid yields an element whose reads fail.
    let app = unsafe { AXUIElement::new_application(pid) };
    // SAFETY: valid element; failure only means the default timeout stays.
    unsafe { app.set_messaging_timeout(MESSAGING_TIMEOUT_SECS) };
    app
}

/// One attribute value. "The element has no such value" is `Ok(None)`; Accessibility being
/// off is `PermissionDenied`; an app that does not answer is an OS error.
fn attribute(element: &AXUIElement, name: &'static str) -> Result<Option<CFRetained<CFType>>> {
    let name = CFString::from_static_str(name);
    let mut value: *const CFType = ptr::null();
    // SAFETY: `value` is a valid out-pointer; on success it holds a +1 reference we adopt.
    let err = unsafe { element.copy_attribute_value(&name, NonNull::from(&mut value)) };
    match err {
        AXError::Success => Ok(NonNull::new(value.cast_mut())
            // SAFETY: Copy rule: we own the returned reference.
            .map(|v| unsafe { CFRetained::from_raw(v) })),
        AXError::APIDisabled => Err(DriverError::PermissionDenied(Permission::Accessibility)),
        AXError::CannotComplete => Err(DriverError::Os {
            operation: "accessibility",
            message: "the app did not respond".into(),
        }),
        _ => Ok(None),
    }
}

fn element(parent: &AXUIElement, name: &'static str) -> Result<Option<CFRetained<AXUIElement>>> {
    Ok(attribute(parent, name)?.and_then(|v| v.downcast::<AXUIElement>().ok()))
}

fn string(element: &AXUIElement, name: &'static str) -> Result<Option<String>> {
    Ok(attribute(element, name)?
        .and_then(|v| v.downcast::<CFString>().ok())
        .map(|s| s.to_string()))
}

pub fn focused_window(app: &AXUIElement) -> Result<Option<CFRetained<AXUIElement>>> {
    element(app, "AXFocusedWindow")
}

pub fn title(window: &AXUIElement) -> Result<Option<String>> {
    Ok(string(window, "AXTitle")?.filter(|t| !t.is_empty()))
}

/// The display the window is on and its global CGRect in points, from its AX position and size.
pub fn window_cg_rect(window: &AXUIElement) -> Option<(u64, CGRect)> {
    let position = attribute(window, "AXPosition")
        .ok()??
        .downcast::<AXValue>()
        .ok()?;
    let size = attribute(window, "AXSize")
        .ok()??
        .downcast::<AXValue>()
        .ok()?;
    let mut origin = CGPoint { x: 0.0, y: 0.0 };
    let mut size_value = CGSize {
        width: 0.0,
        height: 0.0,
    };
    // SAFETY: the out-pointers point at initialized CGPoint/CGSize values of the requested type.
    unsafe {
        if !position.value(
            AXValueType::CGPoint,
            NonNull::new(&mut origin as *mut CGPoint as *mut c_void).unwrap(),
        ) || !size.value(
            AXValueType::CGSize,
            NonNull::new(&mut size_value as *mut CGSize as *mut c_void).unwrap(),
        ) {
            return None;
        }
    }
    if size_value.width <= 0.0 || size_value.height <= 0.0 {
        return None;
    }
    let rect = CGRect {
        origin,
        size: size_value,
    };
    let mut display = 0u32;
    let mut count = 0u32;
    // SAFETY: both out-pointers are valid for one element.
    let err = unsafe { CGGetDisplaysWithRect(rect, 1, &mut display, &mut count) };
    (err == CGError::Success && count > 0).then(|| (u64::from(display), rect))
}

/// The display the window is on, from its AX position and size. Unlike the cursor, this stays
/// right when the user switches windows from the keyboard.
pub fn window_display(window: &AXUIElement) -> Option<u64> {
    window_cg_rect(window).map(|(display, _)| display)
}

/// AXDocument is a file URL string on document-based apps' windows.
pub fn document_path(window: &AXUIElement) -> Result<Option<String>> {
    let Some(raw) = string(window, "AXDocument")? else {
        return Ok(None);
    };
    let Some(url) = CFURL::from_string(None, &CFString::from_str(&raw), None) else {
        return Ok(None);
    };
    if url.scheme().map(|s| s.to_string()).as_deref() != Some("file") {
        return Ok(None);
    }
    Ok(url.to_file_path().map(|p| p.to_string_lossy().into_owned()))
}

/// The element under a global point, as its role and name: `AXButton "Next"`.
/// The element under a point, as a short label, when it belongs to `expected_pid`. The hit-test
/// runs after the click, so the point may now be over another app; reading its text then would
/// leak an excluded app's label into the click (#164).
pub fn element_at(x: f64, y: f64, expected_pid: u32) -> Result<Option<String>> {
    // SAFETY: no arguments; the system-wide element.
    let system = unsafe { AXUIElement::new_system_wide() };
    // SAFETY: valid element; failure only means the default timeout stays.
    unsafe { system.set_messaging_timeout(MESSAGING_TIMEOUT_SECS) };
    let mut hit: *const AXUIElement = ptr::null();
    // SAFETY: `hit` is a valid out-pointer; on success it holds a +1 reference we adopt.
    let err =
        unsafe { system.copy_element_at_position(x as f32, y as f32, NonNull::from(&mut hit)) };
    if err == AXError::APIDisabled {
        return Err(DriverError::PermissionDenied(Permission::Accessibility));
    }
    let Some(hit) = NonNull::new(hit.cast_mut()) else {
        return Ok(None);
    };
    // SAFETY: Copy rule: we own the returned reference.
    let hit = unsafe { CFRetained::from_raw(hit) };
    if pid(&hit) != Some(expected_pid) {
        return Ok(None);
    }
    let role = string(&hit, "AXRole")?;
    let name = match string(&hit, "AXTitle")?.filter(|t| !t.is_empty()) {
        Some(t) => Some(t),
        None => string(&hit, "AXDescription")?.filter(|t| !t.is_empty()),
    };
    Ok(match (role, name) {
        (Some(r), Some(n)) => Some(format!("{r} \"{}\"", clip(&n, 80))),
        (Some(r), None) => Some(r),
        (None, Some(n)) => Some(format!("\"{}\"", clip(&n, 80))),
        (None, None) => None,
    })
}

/// The process an element belongs to, when Accessibility reports it. A failed read is `None`,
/// which an ownership check treats as not the expected app.
fn pid(element: &AXUIElement) -> Option<u32> {
    let mut pid = 0i32;
    // SAFETY: `pid` is a valid out-pointer for the element's process id.
    let err = unsafe { element.pid(NonNull::from(&mut pid)) };
    (err == AXError::Success)
        .then_some(pid)
        .and_then(|pid| u32::try_from(pid).ok())
}

fn clip(s: &str, max: usize) -> String {
    let mut out: String = s.chars().take(max).collect();
    if s.chars().count() > max {
        out.push('…');
    }
    out
}

pub fn selected_text(root: &AXUIElement) -> Result<Option<String>> {
    let Some(focused) = element(root, "AXFocusedUIElement")? else {
        return Ok(None);
    };
    Ok(string(&focused, "AXSelectedText")?.filter(|t| !t.is_empty()))
}

/// A bounded AX read of the captured app's focused window document.
///
/// Unlike [`ui_tree`], this returns document text only: the focused `AXWebArea`/`AXDocument`
/// (its `AXStaticText` leaves, never buttons or groups), or a focused native text area's
/// `AXValue`. A secure text field with focus refuses the whole read; the caller must not fall
/// back to a tree walk in that case. The search prefers a web/document ancestor of the focused
/// element, so an address bar or a page input is not returned as the page.
pub fn document_text(pid: i32, request: &DocumentTextRequest) -> Result<Option<DocumentText>> {
    let app = application(pid);
    let Some(window) = focused_window(&app)? else {
        return Ok(None);
    };
    let max_chars = (request.max_chars as usize).clamp(1, MAX_DOCUMENT_CHARS);
    // A tail read has to reach the document's end, but it must still return before the caller's
    // budget expires: the registry drops a late result, which would lose even the head fallback.
    let deadline = Instant::now()
        + request
            .time_limit
            .unwrap_or(DOCUMENT_WALK_BUDGET)
            .min(DOCUMENT_WALK_BUDGET);
    let focused = element(&app, "AXFocusedUIElement")?;
    if let Some(focused) = &focused
        && let Ok(Some(role)) = string(focused, "AXRole")
        && is_text_role(&role)
        && secure_field(focused, &role)
    {
        return Ok(Some(password_document()));
    }
    // The selection is read from the element that supplies the body, never from the focused
    // element alone: an address bar or search field can hold a selection while the document is
    // elsewhere (#577 review F2).
    if let Some(focused) = &focused
        && let Some((document, selection)) =
            web_document_ancestor(focused, max_chars, request.from_end, deadline)
    {
        return Ok(Some(with_selection(document, selection)));
    }
    if let Some((document, selection)) =
        window_web_document(&window, max_chars, request.from_end, deadline)
    {
        return Ok(Some(with_selection(document, selection)));
    }
    if let Some(focused) = &focused
        && let Some(document) = text_area_document(focused, max_chars, request.from_end)
    {
        return Ok(Some(with_selection(
            document,
            selection_text(focused, max_chars),
        )));
    }
    Ok(Some(no_document_text()))
}

/// The nearest web/document ancestor of `element`, including the element itself. The selection
/// is read from the focused element: it is inside the document found here, so it cannot be the
/// window chrome's (#577 review F2).
fn web_document_ancestor(
    element: &AXUIElement,
    max_chars: usize,
    from_end: bool,
    deadline: Instant,
) -> Option<(DocumentText, Option<(String, bool)>)> {
    let selection = selection_text(element, max_chars);
    if let Some(document) = direct_web_document(element, max_chars, from_end, deadline) {
        return Some((document, selection));
    }
    let mut current = self::element(element, "AXParent").ok().flatten();
    for _ in 0..MAX_DOCUMENT_DEPTH {
        let element = current?;
        if let Some(document) = direct_web_document(&element, max_chars, from_end, deadline) {
            return Some((document, selection));
        }
        current = self::element(&element, "AXParent").ok().flatten();
    }
    None
}

/// The roles whose `AXValue` holds user-entered text rather than page body.
fn is_text_role(role: &str) -> bool {
    matches!(
        role,
        "AXTextArea" | "AXTextField" | "AXComboBox" | "AXSearchField" | "AXSecureTextField"
    )
}

/// A field whose text is refused: a secure role, or one whose subrole cannot be read.
fn secure_field(element: &AXUIElement, role: &str) -> bool {
    role == "AXSecureTextField" || secure_text_field(element) != Some(false)
}

fn is_web_document(element: &AXUIElement) -> bool {
    matches!(
        string(element, "AXRole").ok().flatten().as_deref(),
        Some("AXWebArea" | "AXDocument")
    )
}

/// The element itself when it is a web area or document, read as text.
fn direct_web_document(
    element: &AXUIElement,
    max_chars: usize,
    from_end: bool,
    deadline: Instant,
) -> Option<DocumentText> {
    is_web_document(element)
        .then(|| web_document(element, max_chars, from_end, deadline))
        .flatten()
}

/// The focused element's own text area or field, when it is one.
fn text_area_document(
    element: &AXUIElement,
    max_chars: usize,
    from_end: bool,
) -> Option<DocumentText> {
    let role = string(element, "AXRole").ok().flatten()?;
    if !is_text_role(&role) || secure_field(element, &role) {
        return None;
    }
    let value = string(element, "AXValue").ok().flatten()?;
    if value.trim().is_empty() {
        return None;
    }
    let (text, truncated) = if from_end {
        bounded_tail(&value, max_chars)
    } else {
        bounded(&value, max_chars)
    };
    Some(text_document(text, truncated, from_end))
}

/// The web area or document in the focused window with the largest visible area, with its
/// selection. A single candidate is used as-is; among several, off-screen ones are skipped, so a
/// hidden tab or side panel cannot shadow the visible document (#577 review F3).
fn window_web_document(
    window: &CFRetained<AXUIElement>,
    max_chars: usize,
    from_end: bool,
    deadline: Instant,
) -> Option<(DocumentText, Option<(String, bool)>)> {
    // Locating the document is only the first half of the read: reserve half of the caller's
    // remaining time for the text walk, or a slow window scan can leave every candidate with an
    // expired deadline and turn a promised head fallback into no document at all.
    let now = Instant::now();
    let scan_deadline = now + deadline.saturating_duration_since(now) / 2;
    let mut walk = FindDocuments {
        nodes: 0,
        deadline: scan_deadline,
        found: Vec::new(),
    };
    find_documents(window, 0, &mut walk);
    let candidates = if walk.found.len() > 1 {
        let mut visible: Vec<(f64, CFRetained<AXUIElement>)> = walk
            .found
            .into_iter()
            .filter_map(|element| visible_area(&element).map(|area| (area, element)))
            .collect();
        if visible.is_empty() {
            return None;
        }
        visible.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(Ordering::Equal));
        visible.into_iter().map(|(_, element)| element).collect()
    } else {
        walk.found
    };
    candidates.into_iter().find_map(|element| {
        web_document(&element, max_chars, from_end, deadline)
            .map(|document| (document, selection_text(&element, max_chars)))
    })
}

/// The visible area of an element in points; `None` when it is off every display.
fn visible_area(element: &AXUIElement) -> Option<f64> {
    window_cg_rect(element).map(|(_, rect)| rect.size.width * rect.size.height)
}

struct FindDocuments {
    nodes: u32,
    deadline: Instant,
    found: Vec<CFRetained<AXUIElement>>,
}

fn find_documents(element: &CFRetained<AXUIElement>, depth: u32, walk: &mut FindDocuments) {
    if walk.nodes >= MAX_DOCUMENT_NODES || Instant::now() >= walk.deadline {
        return;
    }
    walk.nodes += 1;
    if is_web_document(element) {
        walk.found.push(element.clone());
        return;
    }
    if depth >= MAX_DOCUMENT_DEPTH {
        return;
    }
    let Some(children) = children(element) else {
        return;
    };
    for index in 0..children.count() {
        let raw = unsafe { children.value_at_index(index) };
        let Some(raw) = NonNull::new(raw.cast_mut().cast::<CFType>()) else {
            continue;
        };
        let value = unsafe { CFRetained::retain(raw) };
        let Ok(child) = value.downcast::<AXUIElement>() else {
            continue;
        };
        find_documents(&child, depth + 1, walk);
    }
}

/// The text of a web area or document: its static-text leaves joined by newlines, bounded.
///
/// A head read stops as soon as it has `max_chars`. A tail read walks to the document's end and
/// keeps the last `max_chars`, so a long page keeps its newest text, while also keeping the true
/// head window: if the walk hits a node, depth or time cap it did not reach the end, the head is
/// returned as a truncated non-tail window and the model never receives a middle chunk.
fn web_document(
    element: &AXUIElement,
    max_chars: usize,
    from_end: bool,
    deadline: Instant,
) -> Option<DocumentText> {
    let mut walk = TextWalk {
        text: String::new(),
        tail: VecDeque::new(),
        chars: 0,
        max: max_chars,
        from_end,
        nodes: 0,
        deadline,
        truncated: false,
        incomplete: false,
    };
    collect_static_text(element, 0, &mut walk);
    if walk.from_end {
        let incomplete = walk.incomplete;
        let tail: String = walk.tail.into_iter().collect();
        if !incomplete && !tail.trim().is_empty() {
            return Some(text_document(tail, walk.truncated, true));
        }
        // The walk stopped before the end, so the tail buffer holds a middle chunk, not the
        // newest text; or the tail is only whitespace while earlier text exists. Hand back the
        // true head window, marked truncated, rather than a middle chunk labelled as the head.
        if walk.text.trim().is_empty() {
            return None;
        }
        return Some(text_document(
            walk.text,
            walk.truncated || incomplete,
            false,
        ));
    }
    if walk.text.trim().is_empty() {
        return None;
    }
    Some(text_document(walk.text, walk.truncated, false))
}

struct TextWalk {
    text: String,
    /// The last `max_chars` characters in a tail read.
    tail: VecDeque<char>,
    chars: usize,
    max: usize,
    from_end: bool,
    nodes: u32,
    deadline: Instant,
    truncated: bool,
    /// The walk stopped at a cap before the document's end.
    incomplete: bool,
}

impl TextWalk {
    fn done(&self) -> bool {
        (!self.from_end && self.chars >= self.max)
            || self.nodes >= MAX_DOCUMENT_NODES
            || Instant::now() >= self.deadline
    }

    /// The walk stopped at a cap; the document continues past what was read.
    fn stop(&mut self) {
        self.truncated = true;
        self.incomplete = true;
    }
}

fn collect_static_text(element: &AXUIElement, depth: u32, walk: &mut TextWalk) {
    if walk.done() {
        walk.stop();
        return;
    }
    walk.nodes += 1;
    let role = string(element, "AXRole").ok().flatten().unwrap_or_default();
    if role == "AXStaticText" {
        if let Ok(Some(value)) = string(element, "AXValue") {
            append(walk, &value);
        }
        return;
    }
    // Inputs are not the page body; a focused field is handled separately.
    if is_text_role(&role) {
        return;
    }
    if depth >= MAX_DOCUMENT_DEPTH {
        walk.stop();
        return;
    }
    let Some(children) = children(element) else {
        return;
    };
    for index in 0..children.count() {
        if walk.done() {
            walk.stop();
            return;
        }
        let raw = unsafe { children.value_at_index(index) };
        let Some(raw) = NonNull::new(raw.cast_mut().cast::<CFType>()) else {
            continue;
        };
        let value = unsafe { CFRetained::retain(raw) };
        let Ok(child) = value.downcast::<AXUIElement>() else {
            continue;
        };
        collect_static_text(&child, depth + 1, walk);
    }
}

fn append(walk: &mut TextWalk, value: &str) {
    if value.trim().is_empty() {
        return;
    }
    // A tail read keeps both windows: the head is the fallback when the walk cannot reach the
    // document's end, the tail is the usual result.
    append_head(walk, value);
    if walk.from_end {
        if !walk.tail.is_empty() {
            push_tail(walk, '\n');
        }
        for character in value.chars() {
            push_tail(walk, character);
        }
    }
}

/// Append to the head window, capped at `max`; a character left out marks the window truncated.
fn append_head(walk: &mut TextWalk, value: &str) {
    if walk.chars >= walk.max {
        walk.truncated = true;
        return;
    }
    if !walk.text.is_empty() {
        walk.text.push('\n');
        walk.chars += 1;
    }
    for character in value.chars() {
        if walk.chars >= walk.max {
            walk.truncated = true;
            break;
        }
        walk.text.push(character);
        walk.chars += 1;
    }
}

/// Keep only the last `max` characters; dropping an earlier one is a truncation, not a walk
/// failure, so the window still ends at the document's end.
fn push_tail(walk: &mut TextWalk, character: char) {
    walk.tail.push_back(character);
    if walk.tail.len() > walk.max {
        walk.tail.pop_front();
        walk.truncated = true;
    }
}

/// `AXSelectedText` on the element or its nearest ancestor that has one, bounded.
fn selection_text(element: &AXUIElement, max_chars: usize) -> Option<(String, bool)> {
    if let Ok(Some(text)) = string(element, "AXSelectedText")
        && !text.trim().is_empty()
    {
        return Some(bounded(&text, max_chars));
    }
    let mut current = self::element(element, "AXParent").ok().flatten();
    for _ in 0..MAX_DOCUMENT_DEPTH {
        let element = current?;
        if let Ok(Some(text)) = string(&element, "AXSelectedText")
            && !text.trim().is_empty()
        {
            return Some(bounded(&text, max_chars));
        }
        current = self::element(&element, "AXParent").ok().flatten();
    }
    None
}

fn bounded(text: &str, max_chars: usize) -> (String, bool) {
    let mut out = String::new();
    for character in text.chars().take(max_chars) {
        out.push(character);
    }
    (out, text.chars().count() > max_chars)
}

/// The last `max_chars` characters of `text`, and whether earlier text was left out.
fn bounded_tail(text: &str, max_chars: usize) -> (String, bool) {
    let count = text.chars().count();
    let skip = count.saturating_sub(max_chars);
    (text.chars().skip(skip).collect(), skip > 0)
}

fn text_document(text: String, truncated: bool, from_end: bool) -> DocumentText {
    DocumentText {
        mode: DocumentTextMode::Text,
        selection: None,
        selection_truncated: false,
        document: Some(text),
        document_truncated: truncated,
        document_from_end: from_end,
    }
}

fn with_selection(mut document: DocumentText, selection: Option<(String, bool)>) -> DocumentText {
    if let Some((text, truncated)) = selection {
        document.selection = Some(text);
        document.selection_truncated = truncated;
    }
    document
}

fn no_document_text() -> DocumentText {
    DocumentText {
        mode: DocumentTextMode::NoPattern,
        selection: None,
        selection_truncated: false,
        document: None,
        document_truncated: false,
        document_from_end: false,
    }
}

fn password_document() -> DocumentText {
    DocumentText {
        mode: DocumentTextMode::Password,
        selection: None,
        selection_truncated: false,
        document: None,
        document_truncated: false,
        document_from_end: false,
    }
}

/// A bounded AX read of the app's focused window for the generic accessible-text reader (#240).
///
/// The caller has already checked Accessibility, the app identity and the capture policy. Each
/// element gets the short messaging timeout before any attribute is read, so one hung element
/// cannot use CoreFoundation's long default. A failed optional attribute is simply absent; the
/// walk is capped by `max_depth`, `max_nodes` and [`WALK_BUDGET`] and marks each node where it
/// stopped, so the caller can treat the tree as partial. Secure text field values are never read.
pub fn ui_tree(pid: u32, request: UiTreeRequest) -> Result<UiNode> {
    let app = application(pid as i32);
    let Some(root) = focused_window(&app)? else {
        return Ok(UiNode::default());
    };
    // The geometry read below is the first attribute read, so it needs the short timeout too.
    // SAFETY: valid element; an unsupported timeout only leaves the previous value.
    unsafe { root.set_messaging_timeout(MESSAGING_TIMEOUT_SECS) };
    let display = window_display(&root).map(DisplayId);
    let mut walk = Walk {
        max_depth: request.max_depth,
        max_nodes: request.max_nodes,
        nodes: 0,
        deadline: Instant::now() + WALK_BUDGET,
        truncated: false,
        used_ids: HashSet::new(),
    };
    let mut tree = read_node(&root, 0, "r", display, &mut walk);
    // A stop recorded by the walk is visible on the root even when the node that tripped it
    // was dropped before it could carry the flag (#240 review).
    tree.truncated |= walk.truncated;
    Ok(tree)
}

struct Walk {
    max_depth: u32,
    max_nodes: u32,
    nodes: u32,
    deadline: Instant,
    /// Set when a budget check dropped an element, including between a parent's check and its
    /// recursion. The root carries the result so no cut disappears with a dropped node.
    truncated: bool,
    /// Identifiers already emitted in this tree. A repeated AXIdentifier is addressed by
    /// position and marked fallback instead of aliasing two nodes.
    used_ids: HashSet<String>,
}

impl Walk {
    /// Whether the node or time budget is spent. The caller returns a partial tree and marks
    /// the element it stopped at as truncated.
    fn exhausted(&self) -> bool {
        self.nodes >= self.max_nodes || Instant::now() >= self.deadline
    }
}

fn read_node(
    element: &AXUIElement,
    depth: u32,
    path: &str,
    display: Option<DisplayId>,
    walk: &mut Walk,
) -> UiNode {
    if walk.exhausted() {
        walk.truncated = true;
        return UiNode::default();
    }
    walk.nodes += 1;
    // SAFETY: valid element; an unsupported timeout only leaves the previous value.
    unsafe { element.set_messaging_timeout(MESSAGING_TIMEOUT_SECS) };

    let platform_role = string(element, "AXRole").ok().flatten().unwrap_or_default();
    let role = role_from(&platform_role);
    let title = string(element, "AXTitle")
        .ok()
        .flatten()
        .map(|text| clip(&text, MAX_NAME_CHARS))
        .filter(|text| !text.trim().is_empty());
    let description = string(element, "AXDescription")
        .ok()
        .flatten()
        .map(|text| clip(&text, MAX_NAME_CHARS))
        .filter(|text| !text.trim().is_empty());
    // AXStaticText carries its text in AXValue, unlike UIA where the Name holds it. A text field
    // keeps its entered value separate from its label so the shared renderer can print both.
    // The value is only read for those roles, and a password field's is never read at all.
    let (name, value) = match role {
        UiRole::StaticText => {
            let text = string(element, "AXValue")
                .ok()
                .flatten()
                .map(|text| clip(&text, MAX_VALUE_CHARS))
                .filter(|text| !text.trim().is_empty());
            (title.or(description).or(text), None)
        }
        UiRole::TextField => {
            let value = match secure_text_field(element) {
                Some(false) => string(element, "AXValue")
                    .ok()
                    .flatten()
                    .map(|text| clip(&text, MAX_VALUE_CHARS))
                    .filter(|text| !text.trim().is_empty()),
                // Secure, or a subrole we could not read: fail closed on the typed value.
                Some(true) | None => None,
            };
            (title.or(description), value)
        }
        _ => (title.or(description), None),
    };

    let mut node = UiNode {
        role,
        platform_role,
        name,
        value,
        bounds: bounds(element, display),
        focused: boolean(element, "AXFocused").unwrap_or(false),
        // Most elements omit AXEnabled when enabled; only an explicit false disables one.
        enabled: boolean(element, "AXEnabled").unwrap_or(true),
        id: stable_node_id(element),
        id_is_fallback: false,
        // Probing is Windows-only for now; an empty set and an empty state mean unknown.
        actions: Vec::new(),
        state: NodeState::default(),
        truncated: false,
        children: Vec::new(),
    };
    assign_identity(&mut node, path, &mut walk.used_ids);
    if depth < walk.max_depth {
        if let Some(children) = children(element) {
            // SAFETY: `index` is below `children.count()`; every AXChildren value is an
            // AXUIElement. Retaining it before the array is released keeps the child alive for
            // the rest of the walk.
            for index in 0..children.count() {
                if walk.exhausted() {
                    walk.truncated = true;
                    node.truncated = true;
                    break;
                }
                let raw = unsafe { children.value_at_index(index) };
                let Some(raw) = NonNull::new(raw.cast_mut().cast::<CFType>()) else {
                    continue;
                };
                // SAFETY: the array holds a +1 reference; take our own before it can be released.
                let value = unsafe { CFRetained::retain(raw) };
                // AXChildren is provider data, not trusted: a value of another CF type is skipped
                // rather than handed to AX calls as if it were an element.
                let Ok(child) = value.downcast::<AXUIElement>() else {
                    continue;
                };
                let child_path = format!("{path}/{}", node.children.len());
                node.children
                    .push(read_node(&child, depth + 1, &child_path, display, walk));
            }
        }
    } else if children(element).is_some_and(|children| children.count() > 0) {
        // The depth bound stopped the walk before a real subtree was read. A leaf at the
        // boundary is complete, so it is not marked (#240 review).
        node.truncated = true;
    }
    node
}

/// The element's platform identity, when AX exposes one. `AXIdentifier` is the primary name;
/// `AXDOMIdentifier` covers web content and is only read when there is no native identifier, so
/// the common case costs one attribute read per node. No identifier leaves the node
/// unaddressable, and the walk then assigns a marked positional fallback.
fn stable_node_id(element: &AXUIElement) -> Option<NodeId> {
    let identifier = string(element, "AXIdentifier")
        .ok()
        .flatten()
        .filter(|value| !value.trim().is_empty());
    let identifier = match identifier {
        Some(identifier) => Some(identifier),
        None => string(element, "AXDOMIdentifier").ok().flatten(),
    };
    ax_node_id(identifier.as_deref())
}

fn ax_node_id(identifier: Option<&str>) -> Option<NodeId> {
    let identifier = identifier.filter(|value| !value.trim().is_empty())?;
    Some(NodeId(format!(
        "ax:{}",
        clip(identifier.trim(), MAX_ID_CHARS)
    )))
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

/// `Some(true)` for a secure text field, `Some(false)` for an ordinary one, and `None` when the
/// subrole could not be read. The caller treats `None` as secure: text it cannot prove safe is
/// never emitted (#240 review).
fn secure_text_field(element: &AXUIElement) -> Option<bool> {
    match string(element, "AXSubrole") {
        Ok(Some(subrole)) => Some(subrole == SECURE_TEXT_FIELD_SUBROLE),
        Ok(None) => Some(false),
        Err(_) => None,
    }
}

fn children(element: &AXUIElement) -> Option<CFRetained<CFArray>> {
    attribute(element, "AXChildren")
        .ok()
        .flatten()?
        .downcast::<CFArray>()
        .ok()
}

fn boolean(element: &AXUIElement, name: &'static str) -> Option<bool> {
    Some(
        attribute(element, name)
            .ok()
            .flatten()?
            .downcast::<CFBoolean>()
            .ok()?
            .value(),
    )
}

/// Bounds as fractions of the window's display, matching the Windows driver. AX positions are
/// global points; a missing display or geometry simply leaves bounds unset.
fn bounds(element: &AXUIElement, display: Option<DisplayId>) -> Option<Rect> {
    let display = display?;
    let position = attribute(element, "AXPosition")
        .ok()
        .flatten()?
        .downcast::<AXValue>()
        .ok()?;
    let size = attribute(element, "AXSize")
        .ok()
        .flatten()?
        .downcast::<AXValue>()
        .ok()?;
    let mut origin = CGPoint { x: 0.0, y: 0.0 };
    let mut size_value = CGSize {
        width: 0.0,
        height: 0.0,
    };
    // SAFETY: the out-pointers point at initialized CGPoint/CGSize values of the requested type.
    unsafe {
        if !position.value(
            AXValueType::CGPoint,
            NonNull::new(&mut origin as *mut CGPoint as *mut c_void).unwrap(),
        ) || !size.value(
            AXValueType::CGSize,
            NonNull::new(&mut size_value as *mut CGSize as *mut c_void).unwrap(),
        ) {
            return None;
        }
    }
    let display = CGDirectDisplayID::try_from(display.0).ok()?;
    let screen = CGDisplayBounds(display);
    if screen.size.width <= 0.0 || screen.size.height <= 0.0 {
        return None;
    }
    let fraction = |value: f64, start: f64, len: f64| ((value - start) / len).clamp(0.0, 1.0);
    Some(Rect {
        x: fraction(origin.x, screen.origin.x, screen.size.width),
        y: fraction(origin.y, screen.origin.y, screen.size.height),
        width: (size_value.width / screen.size.width).clamp(0.0, 1.0),
        height: (size_value.height / screen.size.height).clamp(0.0, 1.0),
    })
}

/// AX role names to the shared [`UiRole`] vocabulary. Text areas read as `TextField` so their
/// `AXValue` is emitted like a UIA text element; unknown roles keep their AX name for the reader.
fn role_from(role: &str) -> UiRole {
    match role {
        "AXWindow" | "AXSheet" | "AXDialog" => UiRole::Window,
        "AXButton" | "AXPopUpButton" | "AXMenuButton" | "AXDisclosureTriangle" => UiRole::Button,
        "AXTextField" | "AXTextArea" | "AXComboBox" | "AXSearchField" => UiRole::TextField,
        "AXStaticText" => UiRole::StaticText,
        "AXLink" => UiRole::Link,
        "AXList" | "AXOutline" | "AXTable" => UiRole::List,
        "AXRow" | "AXOutlineRow" | "AXListItem" => UiRole::ListItem,
        "AXMenu" | "AXMenuBar" => UiRole::Menu,
        "AXMenuItem" | "AXMenuBarItem" => UiRole::MenuItem,
        "AXCheckBox" | "AXRadioButton" | "AXSwitch" => UiRole::CheckBox,
        "AXImage" => UiRole::Image,
        "AXGroup" | "AXScrollArea" | "AXSplitter" | "AXToolbar" | "AXTabGroup" => UiRole::Group,
        "AXWebArea" | "AXDocument" => UiRole::Document,
        _ => UiRole::Unknown,
    }
}

// ---- quiet node actions (P6) -----------------------------------------------------------

/// Locating a node for an action gets a short budget like the Windows engine; a large or slow
/// app yields a refusal instead of a stall.
const ACTION_WALK_BUDGET: Duration = Duration::from_secs(3);
const MAX_ACTION_NODES: u32 = 4_000;
/// The re-read value a set-value action reports back; the caller only compares it.
const MAX_ACTION_VALUE_CHARS: usize = driver::ACTION_VALUE_READ_CAP;

/// What locating the referenced node found.
enum Located {
    One(CFRetained<AXUIElement>),
    None,
    /// The bounded walk ran out of nodes or time before covering the window.
    Truncated,
}

/// One quiet action on a node of the app's focused window. The node is located by the identity
/// the snapshot emitted, never by position; a positional fallback identity, a node that
/// disappeared, a disabled or secure field, or a missing action is refused. `AXPress` and the
/// `AXValue` attribute act through AX, so nothing focuses the control or touches the pointer.
pub fn act_on_node(
    pid: u32,
    id: &str,
    action: &NodeAction,
    max_depth: u32,
    max_nodes: u32,
) -> Result<NodeActionResult> {
    if !id.starts_with("ax:") {
        return Err(DriverError::Expired {
            operation: "act_on_node",
            message: "the node has no stable accessibility identity".into(),
        });
    }
    let Ok(pid) = i32::try_from(pid) else {
        return Err(DriverError::Os {
            operation: "act_on_node",
            message: "the process id is out of range".into(),
        });
    };
    let app = application(pid);
    let Some(window) = focused_window(&app)? else {
        return Err(DriverError::Expired {
            operation: "act_on_node",
            message: "the app has no focused window".into(),
        });
    };
    let element = match locate(&window, id, max_depth, max_nodes) {
        Located::One(element) => element,
        Located::None => {
            return Err(DriverError::Expired {
                operation: "act_on_node",
                message: "the node is no longer in the app's focused window".into(),
            });
        }
        Located::Truncated => {
            return Err(DriverError::Os {
                operation: "act_on_node",
                message: "the window is too large to locate the node safely; take a fresh snapshot"
                    .into(),
            });
        }
    };
    // Most elements omit AXEnabled when enabled; only an explicit false disables one.
    if boolean(&element, "AXEnabled") == Some(false) {
        return Err(DriverError::Os {
            operation: "act_on_node",
            message: "the node is disabled".into(),
        });
    }
    // Fail closed like the read path: only a field proven ordinary may be acted on. A secure
    // field is never pressed or written, and an unreadable subrole proves nothing.
    match secure_text_field(&element) {
        Some(false) => {}
        Some(true) => {
            return Err(DriverError::Os {
                operation: "act_on_node",
                message: "the node is a secure text field".into(),
            });
        }
        None => {
            return Err(DriverError::Os {
                operation: "act_on_node",
                message: "the node's subrole could not be read, so it was not acted on".into(),
            });
        }
    }
    match action {
        NodeAction::Invoke => {
            let press = CFString::from_static_str("AXPress");
            // SAFETY: performs the element's press action; AX decides whether it can.
            let result = unsafe { element.perform_action(&press) };
            match result {
                AXError::Success => Ok(NodeActionResult {
                    dispatched: true,
                    observed_value: None,
                    value_before: None,
                    // State and target observation are Windows-only for now; unknown here.
                    state: NodeState::default(),
                    observation: NodeObservation::default(),
                    clipboard: None,
                }),
                AXError::APIDisabled => {
                    Err(DriverError::PermissionDenied(Permission::Accessibility))
                }
                AXError::ActionUnsupported => Err(DriverError::Os {
                    operation: "act_on_node",
                    message: "the node does not offer the press action".into(),
                }),
                AXError::CannotComplete => Err(DriverError::Os {
                    operation: "act_on_node",
                    message: "the app did not respond to the press".into(),
                }),
                other => Err(DriverError::Os {
                    operation: "act_on_node",
                    message: format!("the node refused the press: {other:?}"),
                }),
            }
        }
        NodeAction::SetValue(value) => {
            let attribute_name = CFString::from_static_str("AXValue");
            let text = CFString::from_str(value);
            // SAFETY: sets the element's value attribute; it does not focus or type.
            let result = unsafe { element.set_attribute_value(&attribute_name, &text) };
            match result {
                AXError::Success => {}
                AXError::APIDisabled => {
                    return Err(DriverError::PermissionDenied(Permission::Accessibility));
                }
                AXError::AttributeUnsupported | AXError::NoValue => {
                    return Err(DriverError::Os {
                        operation: "act_on_node",
                        message: "the node has no value to set".into(),
                    });
                }
                AXError::CannotComplete => {
                    return Err(DriverError::Os {
                        operation: "act_on_node",
                        message: "the app did not respond to the value".into(),
                    });
                }
                other => {
                    return Err(DriverError::Os {
                        operation: "act_on_node",
                        message: format!("the node refused the value: {other:?}"),
                    });
                }
            }
            // One bounded re-read; an absent observation is not evidence of failure. An empty
            // string is a real observation (the app cleared the value), so only a failed read is
            // `None`.
            let observed = string(&element, "AXValue").ok().flatten().map(|value| {
                value
                    .chars()
                    .take(MAX_ACTION_VALUE_CHARS)
                    .collect::<String>()
            });
            Ok(NodeActionResult {
                dispatched: true,
                observed_value: observed,
                value_before: None,
                // State and target observation are Windows-only for now; unknown here.
                state: NodeState::default(),
                observation: NodeObservation::default(),
                clipboard: None,
            })
        }
        // The semantic state verbs are not implemented on this platform yet. Reporting
        // Unsupported keeps the interface identical and lets the ladder fall through. The input
        // verb never reaches this function — the driver refuses it before it walks the tree —
        // but the match still names it so the arm stays exhaustive.
        NodeAction::Type(_)
        | NodeAction::Paste(_)
        | NodeAction::Key(_)
        | NodeAction::Toggle
        | NodeAction::Select
        | NodeAction::Expand
        | NodeAction::Collapse
        | NodeAction::Scroll(_)
        | NodeAction::ScrollTo { .. } => {
            Err(DriverError::unsupported("act_on_node", Platform::MacOs))
        }
    }
}

/// Walk the app's focused window in the same order as `ui_tree` — pre-order, children in index
/// order — and return the node the snapshot labelled with `id`. The snapshot gives an identifier
/// to its first occurrence and a positional fallback to later duplicates, so only the first
/// occurrence here can own it; a positional fallback is never mapped by position.
fn locate(root: &CFRetained<AXUIElement>, id: &str, max_depth: u32, max_nodes: u32) -> Located {
    let mut walk = Locate {
        target: id,
        used: HashSet::new(),
        // The snapshot's own bounds, capped by the action walk's own node allowance.
        max_depth,
        max_nodes: max_nodes.min(MAX_ACTION_NODES),
        nodes: 0,
        deadline: Instant::now() + ACTION_WALK_BUDGET,
    };
    match walk.node(root, 0) {
        Search::Found(element) => Located::One(element),
        Search::NotFound => Located::None,
        Search::Truncated => Located::Truncated,
    }
}

enum Search {
    Found(CFRetained<AXUIElement>),
    NotFound,
    Truncated,
}

struct Locate<'a> {
    target: &'a str,
    /// Identifiers already claimed in this walk, mirroring `Walk::used_ids`.
    used: HashSet<String>,
    /// The depth and node bounds the snapshot was read with. Counting them the same way makes
    /// the walk visit the same nodes, so a deeper duplicate the read never labelled stays
    /// unlabelled here.
    max_depth: u32,
    max_nodes: u32,
    nodes: u32,
    deadline: Instant,
}

impl Locate<'_> {
    fn node(&mut self, element: &CFRetained<AXUIElement>, depth: u32) -> Search {
        // `read_node` checks its budget before counting the node, so a cut node is never
        // labelled; mirror that order.
        if self.nodes >= self.max_nodes || Instant::now() >= self.deadline {
            return Search::Truncated;
        }
        self.nodes += 1;
        // SAFETY: valid element; an unsupported timeout only leaves the previous value.
        unsafe { element.set_messaging_timeout(MESSAGING_TIMEOUT_SECS) };
        if let Some(identity) = stable_node_id(element) {
            // Only the first node to compute an identifier owns it; a duplicate is a positional
            // fallback in the snapshot and must not steal the first occurrence's id.
            if self.used.insert(identity.0.clone()) && identity.0 == self.target {
                return Search::Found(element.clone());
            }
        }
        // `read_node` walks no deeper than its bound, so a deeper node was never labelled.
        if depth >= self.max_depth {
            return Search::NotFound;
        }
        if let Some(children) = children(element) {
            for index in 0..children.count() {
                if self.nodes >= self.max_nodes || Instant::now() >= self.deadline {
                    return Search::Truncated;
                }
                // SAFETY: `index` is below `children.count()`; every AXChildren value is an
                // AXUIElement. Retaining it before the array is released keeps it alive.
                let raw = unsafe { children.value_at_index(index) };
                let Some(raw) = NonNull::new(raw.cast_mut().cast::<CFType>()) else {
                    continue;
                };
                // SAFETY: the array holds a +1 reference; take our own before it can be released.
                let value = unsafe { CFRetained::retain(raw) };
                let Ok(child) = value.downcast::<AXUIElement>() else {
                    continue;
                };
                match self.node(&child, depth + 1) {
                    Search::NotFound => {}
                    outcome => return outcome,
                }
            }
        }
        Search::NotFound
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roles_map_to_the_shared_vocabulary() {
        assert_eq!(role_from("AXWindow"), UiRole::Window);
        assert_eq!(role_from("AXTextField"), UiRole::TextField);
        assert_eq!(role_from("AXStaticText"), UiRole::StaticText);
        assert_eq!(role_from("AXWebArea"), UiRole::Document);
        assert_eq!(role_from("AXOutlineRow"), UiRole::ListItem);
        assert_eq!(role_from("AXSomethingNew"), UiRole::Unknown);
    }

    #[test]
    fn node_id_uses_a_bounded_identifier_and_rejects_an_empty_one() {
        assert_eq!(
            ax_node_id(Some("save-button")),
            Some(NodeId("ax:save-button".into()))
        );
        assert_eq!(ax_node_id(Some("  ")), None);
        assert_eq!(ax_node_id(None), None);
        let long = "x".repeat(MAX_ID_CHARS + 50);
        let id = ax_node_id(Some(&long)).expect("bounded id");
        // The ellipsis marks a clipped identifier; the result is still bounded.
        assert_eq!(id.0.chars().count(), "ax:".len() + MAX_ID_CHARS + 1);
        assert!(id.0.ends_with('…'));
    }

    #[test]
    fn a_tail_walk_stops_at_the_callers_deadline() {
        let walk = TextWalk {
            text: String::new(),
            tail: VecDeque::new(),
            chars: 0,
            max: 100,
            from_end: true,
            nodes: 0,
            deadline: Instant::now(),
            truncated: false,
            incomplete: false,
        };
        assert!(
            walk.done(),
            "an expired deadline stops a tail walk before it reaches the tree end"
        );
    }

    #[test]
    fn fallback_identity_is_marked_and_duplicates_do_not_collide() {
        let mut used = HashSet::new();
        let mut first = UiNode {
            id: Some(NodeId("ax:save".into())),
            ..UiNode::default()
        };
        assign_identity(&mut first, "r", &mut used);
        assert_eq!(first.id, Some(NodeId("ax:save".into())));
        assert!(!first.id_is_fallback);

        let mut duplicate = UiNode {
            id: Some(NodeId("ax:save".into())),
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
}
