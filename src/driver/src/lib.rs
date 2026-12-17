//! The OS-driver interface.
//!
//! Everything Tweakie needs from the operating system goes through [`OsDriver`]: reading the
//! user's context (focused app, selection, cursor, screenshot), the UI tree, input and actions,
//! the global hotkey and secret storage. There is one implementation per platform
//! (`driver-macos`, `driver-windows`); everything above this crate (context
//! compiler, policy, Tool API, model backends, UI shell) is shared.
//!
//! # Behavior contract
//!
//! These rules hold on every platform. Shared code and tests rely on them.
//!
//! - **Degrade, never fail the whole capture.** Each method answers one question. A missing
//!   permission returns [`DriverError::PermissionDenied`], an API the platform or driver does
//!   not have yet returns [`DriverError::Unsupported`], and "nothing there" (no selection, not
//!   a browser) is `Ok(None)`, not an error. The caller turns errors into user-visible notes.
//! - **Capture before showing UI.** Capture methods describe what the user was looking at, so
//!   they read the foreground app as it is now. The caller captures before showing any
//!   Tweakie window; drivers must not bring Tweakie forward as a side effect.
//! - **Never capture Tweakie itself.** Screenshots exclude Tweakie's own windows.
//! - **Normalized coordinates.** Points are fractions (0..=1) of the display that was captured,
//!   origin top-left, so the model reads the same thing on every platform and DPI.
//! - **Thread safety.** A driver is `Send + Sync` and every method may be called from any
//!   thread. If a platform API needs a particular thread (an STA for UI Automation, the main
//!   thread for AppKit), the driver handles that internally.
//! - **Blocking calls.** Methods block. Callers in async code run them on a blocking pool.

use std::collections::HashSet;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

/// Node identity is a boundary value (`contracts`), re-exported because it is a field of
/// [`UiNode`] and the address a quiet action names; platform drivers build it without another
/// dependency edge.
pub use contracts::{NodeId, NodeRef};

mod focus;
mod snapshot;

pub use focus::{Change, FocusEvents, Observed};
pub use snapshot::{
    Expiry, NodeResolution, SnapshotPublisher, SnapshotResolver, SnapshotStore, SnapshotTarget,
    UiSnapshot,
};

pub type Result<T> = std::result::Result<T, DriverError>;

/// The one trait every platform implements. Methods are grouped by the areas of issue #11:
/// capture, UI tree, input and actions, hotkey, secret storage.
pub trait OsDriver: Send + Sync {
    /// Which platform this driver is for.
    fn platform(&self) -> Platform;

    // ---- permissions -------------------------------------------------------------------

    /// State of every OS permission capture depends on. Platforms without a permission model
    /// for an item report it as [`PermissionState::Granted`] or leave it out.
    fn permissions(&self) -> Vec<PermissionStatus>;

    /// Ask the OS to prompt for (or open the settings page of) one permission. Returns once the
    /// request is made, not once the user answers.
    fn request_permission(&self, permission: Permission) -> Result<()>;

    // ---- capture -----------------------------------------------------------------------

    /// The app and window the user is looking at.
    fn focused_app(&self) -> Result<FocusedApp>;

    /// The frontmost application window that is not Tweakie's own: the app the user was in
    /// before focus returned to Tweakie's open panel (#605). Read-only, like
    /// [`Self::focused_app`]. The default reports [`DriverError::Unsupported`].
    fn app_behind_own(&self) -> Result<FocusedApp> {
        Err(DriverError::unsupported("app_behind_own", self.platform()))
    }

    /// What the OS still knows about `pid`, read fresh. `None` means no process has that pid.
    ///
    /// A live reader handle stores the pid and creation stamp when it is minted and calls this
    /// before a later expand, so a closed process or a reused pid is detected (#226). Drivers
    /// that cannot query processes keep the default: validation then reports `unverified`
    /// instead of claiming the handle is live.
    fn process_identity(&self, pid: u32) -> Result<Option<ProcessIdentity>> {
        let _ = pid;
        Err(DriverError::unsupported(
            "process_identity",
            self.platform(),
        ))
    }

    /// Whether `window` still names an existing window of `pid` on this platform. Read-only; it
    /// never focuses, activates or inspects the window. Platforms recycle window ids, so the
    /// owner check rejects a stale id that now belongs to another process. The default is for
    /// drivers with no window ids.
    fn window_exists(&self, window: WindowId, pid: u32) -> Result<bool> {
        let _ = (window, pid);
        Err(DriverError::unsupported("window_exists", self.platform()))
    }

    /// The top-level windows `pid` owns: the id, its title, whether it still exists and whether
    /// it is the window in front. Read-only; it never focuses, raises, resizes or closes one.
    /// The default reports [`DriverError::Unsupported`].
    fn app_windows(&self, pid: u32) -> Result<Vec<AppWindow>> {
        let _ = pid;
        Err(DriverError::unsupported("app_windows", self.platform()))
    }

    /// `pid`'s frontmost on-screen window where the platform can name one. The capture samples
    /// it at the same moment it reads the app, so a reader can revisit that window after
    /// Tweakie's panel is frontmost (#418). Kept out of [`Self::focused_app`] so hot focus polls
    /// (recorder ticks, the return-tail watcher) do not pay for a window enumeration. The
    /// default is for drivers whose [`FocusedApp`] already carries the window.
    fn front_window(&self, pid: u32) -> Result<Option<WindowId>> {
        let _ = pid;
        Ok(None)
    }

    /// Text selected in `app`'s focused element, or `None` when nothing is selected.
    ///
    /// Drivers read the selection from `app` itself where the platform allows it, so a focus
    /// change while the read runs cannot return another app's text (#164). Callers pass the app
    /// only after its stable id is allowed; `None` is reserved for an unbound driver probe.
    fn selected_text(&self, app: Option<&FocusedApp>) -> Result<Option<String>>;

    /// URL of the active tab when `app` is a supported browser, else `None`.
    fn browser_url(&self, app: &FocusedApp) -> Result<Option<String>>;

    /// A bounded accessibility read of a captured window's document: the current selection and up
    /// to `max_chars` of the document text, never the app's DOM or UI tree. The request names the
    /// process and, when known, the captured window and creation stamp, so a focus change while
    /// the read runs cannot return another app's text. `Ok(None)` means no window to read; the
    /// mode on a result says why the window's document could not be read.
    fn document_text(&self, _request: &DocumentTextRequest) -> Result<Option<DocumentText>> {
        Err(DriverError::unsupported("document_text", self.platform()))
    }

    /// Cursor position on the display it is on.
    fn cursor(&self) -> Result<CursorPosition>;

    /// How long since the user last touched the keyboard or mouse.
    ///
    /// `Ok(None)` means this platform or driver cannot answer. Unlike the other queries, a
    /// missing API is reported as "unknown" rather than an `Unsupported` error, so a caller can
    /// treat it as no signal without turning it into a user-visible note. The drivers that can
    /// answer return the session-wide idle time: input delivered to the user's desktop counts,
    /// and no permission is required on either platform.
    fn idle_time(&self) -> Result<Option<Duration>> {
        Ok(None)
    }

    /// JPEG of one display, without Tweakie's own windows, scaled so the long edge is at most
    /// `request.max_dimension` pixels. When `request.cursor_crop` is set, the result also carries
    /// a full-resolution crop around that point, from the same capture.
    fn screenshot(&self, request: &ScreenshotRequest) -> Result<Screenshot>;

    /// Replace the stable ids of apps whose pixels and text may leave the device (#177). Empty
    /// means no app is allowed. A driver applies this policy to text, UI trees and screenshots;
    /// unidentified apps are always excluded. The default is for drivers with no capture path.
    fn set_allowed_apps(&self, apps: Vec<String>) {
        let _ = apps;
    }

    /// The shared, cheap-to-clone policy. Clones observe the same allowances and revision.
    fn capture_policy(&self) -> CapturePolicy {
        CapturePolicy::default()
    }

    /// Whether `app` is not on the user's allowlist.
    fn is_excluded(&self, app: &FocusedApp) -> bool {
        self.capture_policy().is_excluded(app)
    }

    /// Changes whenever the allowances change. Captures compare it before and after slow reads.
    fn capture_policy_revision(&self) -> u64 {
        self.capture_policy().revision()
    }

    /// The apps running now, for the Settings switches: stable id, label and visible window count.
    /// Tweakie itself is never listed. A driver that cannot list them returns
    /// [`DriverError::Unsupported`]; Settings keeps showing the saved allowances without adding
    /// any new ones.
    fn running_apps(&self) -> Result<Vec<RunningApp>> {
        Err(DriverError::unsupported("running_apps", self.platform()))
    }

    /// The displays that can be captured right now. Callers pass an id to
    /// [`ScreenshotRequest::display`]. The order is unspecified; a driver that cannot list them
    /// returns [`DriverError::Unsupported`], and callers capture only the display under the
    /// cursor.
    fn displays(&self) -> Result<Vec<DisplayId>> {
        Err(DriverError::unsupported("displays", self.platform()))
    }

    /// Bounds of `display` in global screen logical points (origin top-left of primary display).
    fn display_bounds(&self, display: DisplayId) -> Result<Rect> {
        let _ = display;
        Err(DriverError::unsupported("display_bounds", self.platform()))
    }

    /// Visible top-level application windows in front-to-back Z-order, for model-free geometry
    /// and occlusion scoring (`AttentionWorkingSet`). Tweakie's own windows are never listed.
    /// When an app is excluded by [`CapturePolicy`], its `app` and `title` are redacted to
    /// `None` while `rect` is kept so the window still acts as a geometric obstacle/occluder
    /// without leaking identity.
    fn visible_windows(&self) -> Result<Vec<VisibleWindow>> {
        Err(DriverError::unsupported("visible_windows", self.platform()))
    }

    /// How many visible top-level windows are modal dialogs right now, counted as a visible,
    /// enabled window whose owner is disabled. `pid` narrows the count to one app; `None` counts
    /// the session. Read-only; the default is unsupported.
    fn modal_dialogs(&self, pid: Option<u32>) -> Result<usize> {
        let _ = pid;
        Err(DriverError::unsupported("modal_dialogs", self.platform()))
    }

    /// Watch window geometry without changing it. `on_change` runs on a driver-owned thread when
    /// a window moved, was resized, shown, hidden, closed or reordered, so a caller that scores
    /// occlusion from [`OsDriver::visible_windows`] re-reads it on change instead of on a timer.
    /// Every change wakes the caller: a callback that pays per call throttles its own work and
    /// keeps the change marked, because a dropped trailing event would leave the list stale. The
    /// callback carries nothing: the list is the source of truth, and a caller reads it itself.
    /// Tweakie's own windows never wake it. Platforms that cannot watch return
    /// [`DriverError::Unsupported`]; callers keep a slow fallback read.
    ///
    /// Windows hooks `EVENT_OBJECT_SHOW`, `HIDE`, `LOCATIONCHANGE`, `DESTROY` and `REORDER` for
    /// top-level windows and skips Tweakie's own process. macOS observes the virtual-desktop
    /// (Space) change and app activation/hide/unhide notifications — the workspace events
    /// available without Accessibility permission; activating Tweakie itself does not wake it,
    /// and a window moved inside one Space is left to the caller's fallback.
    fn watch_geometry(&self, on_change: GeometryCallback) -> Result<WatchId> {
        let _ = on_change;
        Err(DriverError::unsupported("watch_geometry", self.platform()))
    }

    /// Stop a watch started by [`OsDriver::watch_geometry`]. Unknown ids are ignored.
    fn unwatch_geometry(&self, id: WatchId) -> Result<()> {
        let _ = id;
        Ok(())
    }

    // ---- UI tree -----------------------------------------------------------------------

    /// Accessibility tree of the focused window (AX on macOS, UI Automation on Windows). A
    /// driver returns an error instead of the tree when the foreground app is unallowed or its
    /// stable identity cannot be read (fail closed).
    fn ui_tree(&self, request: &UiTreeRequest) -> Result<UiNode>;

    /// The menu or popup window `owner` just opened, read as its own accessibility tree. A menu
    /// can live in a top-level window outside the bound window's tree; this bounded read finds
    /// that window and walks it instead. Exactly one candidate is accepted: none by the deadline
    /// is `Expired`, several are [`DriverError::Ambiguous`], and the caller never picks one by
    /// position. The default reports `Unsupported`.
    fn popup_tree(&self, _request: &PopupTreeRequest) -> Result<PopupTree> {
        Err(DriverError::unsupported("popup_tree", self.platform()))
    }

    /// Whether this driver can read the popup window an action opened. `open-menu` is refused
    /// before the press when it cannot, so a platform without the follow-up read never presses
    /// blindly. The default is `false`.
    fn supports_popup_tree(&self) -> bool {
        false
    }

    /// Whether this driver can send text into a focused node. `type` is refused before Guard
    /// when it cannot, so a platform without input synthesis answers `Unsupported` instead of
    /// offering a confirmation card for an action that cannot run. The default is `false`.
    fn supports_input(&self) -> bool {
        false
    }

    /// Whether this driver can read a bound window while another window is in front. `desktop.read`
    /// asks before it uses a cached snapshot too, because that path never reaches `ui_tree` and
    /// would otherwise report a background read this platform cannot make. The default is `false`.
    fn supports_background_read(&self) -> bool {
        false
    }

    /// Whether this driver can act on a bound window without bringing it forward. `desktop.act`
    /// asks before the authorization card, so a platform without the capability answers
    /// `Unsupported` instead of asking the user to authorize an action that cannot run. The
    /// default is `false`.
    fn supports_background_act(&self) -> bool {
        false
    }

    /// The popup windows visible now, for the baseline an `open-menu` read compares against. The
    /// caller samples this before the action and passes it as [`PopupTreeRequest::before`]. The
    /// default reports [`DriverError::Unsupported`].
    fn popup_windows(&self, _request: &PopupWindowRequest) -> Result<Vec<WindowId>> {
        Err(DriverError::unsupported("popup_windows", self.platform()))
    }

    /// The focused text control's caret line, column and a bounded line window (Windows UI
    /// Automation TextPattern; #236). Read-only: the driver must not focus, click, type, scroll,
    /// write the clipboard or change the selection. `Ok(None)` means the focused control exposes
    /// no active caret, or the request is unbound (no `expected_pid`). The default keeps a driver
    /// without a caret channel source-compatible and reports [`DriverError::Unsupported`].
    fn text_caret(&self, _request: &CaretRequest) -> Result<Option<TextCaret>> {
        Err(DriverError::unsupported("text_caret", self.platform()))
    }

    // ---- input and actions -------------------------------------------------------------

    /// Perform one input action. Policy checks happen before this call, not inside drivers.
    fn perform(&self, action: &InputAction) -> Result<()>;

    /// Perform one quiet accessibility action on a node from the current snapshot (P6). The
    /// driver finds the node by the stable identity the snapshot emitted — never by position —
    /// and activates it through the platform pattern, without focusing, moving the pointer,
    /// clicking or writing the clipboard. A node whose identity does not resolve in the bound
    /// window is refused rather than approximated. The default reports `Unsupported`.
    fn act_on_node(&self, _request: &NodeActionRequest) -> Result<NodeActionResult> {
        Err(DriverError::unsupported("act_on_node", self.platform()))
    }

    // ---- hotkey ------------------------------------------------------------------------

    /// Register a system-wide hotkey. `on_press` runs on a driver-owned thread each time it is
    /// pressed. Returns [`DriverError::HotKeyTaken`] when another app owns the combination.
    fn register_hotkey(&self, hotkey: HotKey, on_press: HotKeyCallback) -> Result<HotKeyId>;

    /// Remove a hotkey registered by this driver. Unknown ids are ignored.
    fn unregister_hotkey(&self, id: HotKeyId) -> Result<()>;

    // ---- secret storage ----------------------------------------------------------------

    /// Read a secret (API key, token) stored under `account` for the Tweakie service.
    fn secret_get(&self, account: &str) -> Result<Option<String>>;

    /// Store or replace a secret.
    fn secret_set(&self, account: &str, value: &str) -> Result<()>;

    /// Delete a secret. Missing secrets are not an error.
    fn secret_delete(&self, account: &str) -> Result<()>;

    // ---- network -----------------------------------------------------------------------

    /// The HTTP(S) proxy the user set in the OS network settings, read fresh on each call so a
    /// change takes effect. GUI apps do not inherit shell proxy variables, so Tweakie passes it
    /// to child processes (the Claude Code CLI) that would otherwise connect directly.
    ///
    /// Only a manual proxy is read. A proxy auto-config (PAC) script or auto-detect is not
    /// followed: where the platform can tell (Windows), a machine configured only that way is
    /// an error, not an empty proxy.
    fn system_proxy(&self) -> Result<SystemProxy> {
        Err(DriverError::unsupported("system_proxy", self.platform()))
    }

    // ---- attention (ADR-0003) ------------------------------------------------------------

    /// Watch the user's clicks and scrolls without changing them (a listen-only tap).
    /// `on_event` runs on a driver-owned thread. Key presses are never reported. Each event names
    /// the app it belonged to, read when it happened ([`AppRef`]), so a caller can leave an
    /// excluded app's input out without depending on the frontmost app when it is reported.
    fn watch_input(&self, on_event: InputEventCallback) -> Result<WatchId> {
        let _ = on_event;
        Err(DriverError::unsupported("watch_input", self.platform()))
    }

    /// Stop a watch started by [`OsDriver::watch_input`]. Unknown ids are ignored.
    fn unwatch_input(&self, id: WatchId) -> Result<()> {
        let _ = id;
        Ok(())
    }

    /// Watch the pointer for movement, without changing it (a listen-only watch). `on_move` runs
    /// on a driver-owned thread at most about once per 50 ms while the pointer moves, and is not
    /// called while it is still. Keep the callback short: on some platforms it runs inside the
    /// OS event callback.
    fn watch_motion(&self, on_move: MotionCallback) -> Result<WatchId> {
        let _ = on_move;
        Err(DriverError::unsupported("watch_motion", self.platform()))
    }

    /// Stop a watch started by [`OsDriver::watch_motion`]. Unknown ids are ignored.
    fn unwatch_motion(&self, id: WatchId) -> Result<()> {
        let _ = id;
        Ok(())
    }

    /// Watch the frontmost app without changing it. `on_change` runs on a driver-owned thread
    /// when another window becomes the foreground one, with the frontmost app's pid (`None`
    /// when the platform cannot name it). Callers that need more re-read [`OsDriver::focused_app`]
    /// — one OS query per change instead of one per poll. Platforms that cannot watch focus
    /// return [`DriverError::Unsupported`]; callers keep a slow fallback read.
    ///
    /// Windows reports every foreground-window change (`EVENT_SYSTEM_FOREGROUND`), including a
    /// switch between windows of one app. macOS reports app activation (NSWorkspace), the
    /// source `focused_app` already reads; a window switch inside one app is left to the
    /// caller's fallback.
    fn watch_focus(&self, on_change: FocusCallback) -> Result<WatchId> {
        let _ = on_change;
        Err(DriverError::unsupported("watch_focus", self.platform()))
    }

    /// Stop a watch started by [`OsDriver::watch_focus`]. Unknown ids are ignored.
    fn unwatch_focus(&self, id: WatchId) -> Result<()> {
        let _ = id;
        Ok(())
    }

    /// Why recording must pause right now (a password field has Secure Input on, the screen is
    /// locked), or `None` when it may record.
    fn capture_pause(&self) -> Result<Option<PauseReason>> {
        Err(DriverError::unsupported("capture_pause", self.platform()))
    }
}

/// Service name secrets are stored under (Keychain service, Credential Manager target prefix).
pub const SECRET_SERVICE: &str = "app.tweakie";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    MacOs,
    Windows,
    Linux,
    Other,
}

impl Platform {
    pub fn current() -> Self {
        if cfg!(target_os = "macos") {
            Self::MacOs
        } else if cfg!(windows) {
            Self::Windows
        } else if cfg!(target_os = "linux") {
            Self::Linux
        } else {
            Self::Other
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::MacOs => "macOS",
            Self::Windows => "Windows",
            Self::Linux => "Linux",
            Self::Other => "this platform",
        }
    }
}

// ---- errors ----------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DriverError {
    /// The platform or this driver does not implement the operation (yet).
    Unsupported {
        operation: &'static str,
        platform: Platform,
    },
    /// The OS refused because a permission is off.
    PermissionDenied(Permission),
    /// Another app already owns the hotkey.
    HotKeyTaken(HotKey),
    /// The OS call failed. `message` is short and safe to show the user.
    Os {
        operation: &'static str,
        message: String,
    },
    /// The process or window the read was bound to is gone, or its pid was reused (#418). The
    /// capture is stale, not the platform: callers report this as `Expired`.
    Expired {
        operation: &'static str,
        message: String,
    },
    /// The read cannot run against the captured target, but nothing failed (#418): for example
    /// the foreground is Tweakie's own panel and the capture has no usable window binding.
    /// Callers report this as `Downgraded` instead of a failure.
    Skipped {
        operation: &'static str,
        message: String,
    },
    /// More than one element matches the requested identity, so the platform refuses to pick
    /// one by position.
    Ambiguous {
        operation: &'static str,
        message: String,
    },
}

impl DriverError {
    pub fn unsupported(operation: &'static str, platform: Platform) -> Self {
        Self::Unsupported {
            operation,
            platform,
        }
    }

    /// The user-visible note for this failure. Both the tool layer and the action engines turn a
    /// driver error into one `Issue`, so the kind mapping lives here once.
    pub fn issue(self) -> contracts::Issue {
        let kind = match &self {
            Self::Unsupported { .. } => contracts::IssueKind::Unsupported,
            Self::PermissionDenied(_) => contracts::IssueKind::PermissionDenied,
            Self::Expired { .. } => contracts::IssueKind::Expired,
            Self::Skipped { .. } => contracts::IssueKind::Downgraded,
            Self::Ambiguous { .. } => contracts::IssueKind::Ambiguous,
            Self::HotKeyTaken(_) | Self::Os { .. } => contracts::IssueKind::Failed,
        };
        contracts::Issue::new(kind, self.to_string())
    }
}

impl fmt::Display for DriverError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported {
                operation,
                platform,
            } => {
                write!(f, "{operation} is not supported on {} yet", platform.name())
            }
            Self::PermissionDenied(p) => write!(f, "{} off", p.label()),
            Self::HotKeyTaken(h) => write!(f, "{h} is used by another app"),
            Self::Os { operation, message } => write!(f, "{operation} failed: {message}"),
            Self::Expired { operation, message } => {
                write!(f, "{operation} skipped: {message} (the capture expired)")
            }
            Self::Skipped { operation, message } => write!(f, "{operation} skipped: {message}"),
            Self::Ambiguous { operation, message } => {
                write!(f, "{operation} refused: {message}")
            }
        }
    }
}

impl std::error::Error for DriverError {}

// ---- permissions -----------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Permission {
    /// Window titles, selected text, UI tree, synthetic input (macOS Accessibility).
    Accessibility,
    /// Screenshots (macOS Screen Recording; Windows Graphics Capture consent where it applies).
    ScreenCapture,
    /// Scripting other apps, e.g. reading a browser URL (macOS Automation).
    Automation,
}

impl Permission {
    /// Short name used in capture notes, e.g. "Accessibility off".
    pub fn label(self) -> &'static str {
        match self {
            Self::Accessibility => "Accessibility",
            Self::ScreenCapture => "Screen Recording",
            Self::Automation => "Automation",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionState {
    Granted,
    Denied,
    /// The OS has not asked the user yet, or cannot tell.
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PermissionStatus {
    pub permission: Permission,
    pub state: PermissionState,
}

// ---- capture types ---------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FocusedApp {
    /// Display name ("Safari", "Microsoft Edge").
    pub name: Option<String>,
    /// Stable app identifier: bundle id on macOS, AppUserModelID or executable path on Windows.
    pub id: Option<String>,
    pub pid: Option<u32>,
    pub window_title: Option<String>,
    /// File backing the focused window, when the app exposes one (AXDocument on macOS).
    pub document_path: Option<String>,
    /// The display the focused window is on, when the driver can tell. This is the window's
    /// monitor, not the cursor's: a keyboard switch moves no pointer.
    pub display: Option<DisplayId>,
    /// The focused top-level window, when the platform can name it (`HWND`) and it belongs to
    /// the reported app process. A live reader handle keeps it so a later expand can tell
    /// whether the window is still open (#226). A UWP app's window belongs to its frame host, not
    /// the hosted process, so the handle keeps no window there and validates by pid instead.
    pub window: Option<WindowId>,
}

/// A platform window id: an `HWND` on Windows, a window number on macOS. Opaque to callers; it
/// is only compared and passed back to [`OsDriver::window_exists`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WindowId(pub u64);

/// What the OS still says about a process a live handle names. `started_at` is an opaque
/// platform creation stamp (Windows `FILETIME` ticks); comparing it detects PID reuse.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessIdentity {
    pub pid: u32,
    pub started_at: Option<u64>,
}

/// An app running now, as the Settings picker lists it (#164).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunningApp {
    /// Stable id: bundle id on macOS, executable path on Windows.
    pub id: String,
    /// Display name for the picker only ("Safari", "Microsoft Edge").
    pub label: String,
    /// Visible windows it owns, where the driver counts them; `None` where it does not.
    pub windows: Option<usize>,
}

/// The longest window title a driver reports, so a misbehaving app cannot make the listing
/// arbitrarily large.
pub const MAX_WINDOW_TITLE_CHARS: usize = 200;

/// One top-level window an app owns, as listed by [`OsDriver::app_windows`]. Identity and
/// metadata only: nothing here is read from the window's content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppWindow {
    /// An opaque platform window id, meaningful only to this driver.
    pub window: WindowId,
    /// The window's title, when it has one, bounded to [`MAX_WINDOW_TITLE_CHARS`].
    pub title: Option<String>,
    /// The window still exists. The bound window keeps an entry even while hidden, so its
    /// absence from the visible list is not mistaken for a closed window.
    pub exists: bool,
    /// This window is the one the user is looking at.
    pub foreground: bool,
}

/// One visible top-level window in front-to-back Z-order, with bounds normalized to `display`.
#[derive(Debug, Clone, PartialEq)]
pub struct VisibleWindow {
    /// Opaque window identifier used only for local, model-free geometry docking continuity when
    /// `app` is redacted by [`CapturePolicy`]. Never sent to a model.
    pub window_id: u64,
    /// Stable app id when allowed by [`CapturePolicy`]; `None` when the window belongs to an
    /// excluded or unidentified app.
    pub app: Option<String>,
    /// Window title when allowed by [`CapturePolicy`]; `None` when excluded or untitled.
    pub title: Option<String>,
    /// Display that contains the window.
    pub display: DisplayId,
    /// Window bounds as fractions (0..=1) of `display`, origin top-left.
    pub rect: Rect,
    /// Whether this window belongs to the currently focused application and is its front window.
    pub focused: bool,
}

/// The default-deny policy for every model-bound capture (#177).
///
/// Only stable ids grant access: bundle ids on macOS and executable paths on Windows. Empty,
/// missing and unreadable identities grant nothing. Display names are labels, never keys.
/// Clones share the same allowances and revision, so the driver and Recorder see one decision.
#[derive(Debug, Clone, Default)]
pub struct CapturePolicy {
    keys: Arc<RwLock<HashSet<String>>>,
    revision: Arc<AtomicU64>,
}

impl CapturePolicy {
    /// Replace the whole allowlist. Empty and whitespace-only entries are ignored, and duplicate
    /// ids collapse case-insensitively. An unchanged list does not invalidate in-flight captures.
    pub fn set(&self, apps: Vec<String>) {
        let keys = apps.iter().filter_map(|app| normalized_key(app)).collect();
        let mut current = self.keys.write().unwrap_or_else(|e| e.into_inner());
        if *current == keys {
            return;
        }
        *current = keys;
        self.revision.fetch_add(1, Ordering::SeqCst);
    }

    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::SeqCst)
    }

    /// Whether at least one app may appear. Capture can return no image when this is false.
    pub fn allows_any(&self) -> bool {
        !self
            .keys
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
    }

    /// Whether `app` is denied. Tweakie itself is denied even if its id was somehow allowed.
    pub fn is_excluded(&self, app: &FocusedApp) -> bool {
        self.is_excluded_parts(app.id.as_deref(), app.pid)
    }

    /// [`Self::is_excluded`] for an input event's app.
    pub fn is_excluded_ref(&self, app: &AppRef) -> bool {
        self.is_excluded_parts(app.id.as_deref(), app.pid)
    }

    /// [`Self::exclusion`] for parts already read from a window owner.
    pub fn exclusion_parts(&self, id: Option<&str>, pid: Option<u32>) -> Exclusion {
        if pid == Some(std::process::id()) {
            return Exclusion::SelfPanel;
        }
        let Some(id) = id.and_then(normalized_key) else {
            return Exclusion::Denied;
        };
        if self
            .keys
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&id)
        {
            Exclusion::Allowed
        } else {
            Exclusion::Denied
        }
    }

    /// The three-way answer for `app` (#418). [`Self::is_excluded`] is `!= Allowed`, so every
    /// existing caller keeps its deny behaviour.
    pub fn exclusion(&self, app: &FocusedApp) -> Exclusion {
        self.exclusion_parts(app.id.as_deref(), app.pid)
    }

    /// [`Self::exclusion`] for an input event's app.
    pub fn exclusion_ref(&self, app: &AppRef) -> Exclusion {
        self.exclusion_parts(app.id.as_deref(), app.pid)
    }

    /// Whether `app` is denied, including Tweakie itself.
    pub fn is_excluded_parts(&self, id: Option<&str>, pid: Option<u32>) -> bool {
        self.exclusion_parts(id, pid) != Exclusion::Allowed
    }
}

/// Why an app may not be read (#418). Denied apps are never read; Tweakie itself is `Self`, which
/// only means the foreground is our own panel — the window a capture bound to may still be valid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exclusion {
    Allowed,
    Denied,
    SelfPanel,
}

/// One matching key: trimmed and lowercased, or `None` for an empty value. On Windows a path
/// id uses `\`, so a hand-typed `/` form of the same path still matches the executable path
/// the driver reports (#164).
fn normalized_key(value: &str) -> Option<String> {
    let value = value.trim().to_lowercase();
    if value.is_empty() {
        return None;
    }
    if cfg!(target_os = "windows") {
        return Some(value.replace('/', "\\"));
    }
    Some(value)
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CursorPosition {
    /// Platform display identifier, passed back in [`ScreenshotRequest::display`].
    pub display: DisplayId,
    /// Fractions (0..=1) of that display, origin top-left.
    pub x: f64,
    pub y: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DisplayId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScreenshotRequest {
    /// Display to capture; `None` means the display under the cursor, else the main display.
    pub display: Option<DisplayId>,
    /// Long edge in pixels after scaling.
    pub max_dimension: u32,
    pub include_cursor: bool,
    /// A full-resolution crop to take from the same capture, when `Some`.
    pub cursor_crop: Option<CursorCropRequest>,
}

impl Default for ScreenshotRequest {
    fn default() -> Self {
        Self {
            display: None,
            max_dimension: 1568,
            include_cursor: true,
            cursor_crop: None,
        }
    }
}

/// A full-resolution crop around a point on the captured display (ADR-0003): small text stays
/// legible without keeping full-resolution frames.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CursorCropRequest {
    /// The point to center on, as fractions (0..=1) of the display, origin top-left.
    pub at: (f64, f64),
    /// Width and height of the crop in physical pixels. The driver clamps the crop to the
    /// display, moving it inside rather than shrinking it where the point is near an edge.
    pub size: (u32, u32),
}

#[derive(Clone, PartialEq)]
pub struct Screenshot {
    pub jpeg: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub display: DisplayId,
    /// The full-resolution crop around the cursor, when [`ScreenshotRequest::cursor_crop`] asked
    /// for one and the driver can produce it. A driver that cannot crop returns `None` here and
    /// still returns the screenshot, so the frame is recorded without one.
    pub cursor_crop: Option<ScreenshotCrop>,
}

/// The full-resolution crop around the cursor, taken from the same capture as the screenshot.
#[derive(Clone, PartialEq)]
pub struct ScreenshotCrop {
    pub jpeg: Vec<u8>,
    /// The part of the display the crop shows, as fractions (0..=1), origin top-left:
    /// `(x, y, width, height)`, clamped to the display.
    pub region: (f64, f64, f64, f64),
}

impl fmt::Debug for Screenshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Screenshot")
            .field("jpeg_bytes", &self.jpeg.len())
            .field("width", &self.width)
            .field("height", &self.height)
            .field("display", &self.display)
            .field(
                "cursor_crop_bytes",
                &self.cursor_crop.as_ref().map(|crop| crop.jpeg.len()),
            )
            .finish()
    }
}

// ---- UI tree types ---------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UiTreeRequest {
    /// Levels below the window to read. Deep trees are slow on both platforms.
    pub max_depth: u32,
    /// Stop after this many nodes.
    pub max_nodes: u32,
    /// When set, the driver reads only this process's frontmost window. A different frontmost
    /// app is refused instead of read, so a focus change between context capture and the tree
    /// read cannot return another app's text under the captured app's identity (#240). `None`
    /// keeps the unbound behaviour used by the context compiler's probe.
    pub expected_pid: Option<u32>,
    /// The top-level window the capture bound to (#418). It lets a read run while Tweakie's own
    /// panel is frontmost: the driver reads this window of `expected_pid` instead of refusing.
    /// `None` keeps the pre-#418 behaviour (Tweakie in front is refused).
    pub expected_window: Option<WindowId>,
    /// The process creation stamp sampled with the binding. A different stamp at read time means
    /// the pid was reused and the read expires; `None` when the platform cannot report it.
    pub expected_started_at: Option<u64>,
    /// Read `expected_window` even when it is not the foreground window. The binding checks
    /// still apply — live process and window, same creation stamp, capture allowlist and pause —
    /// but the foreground rule is skipped. Requires `expected_window`; platforms without a
    /// background read refuse it. `false` keeps the foreground behaviour.
    pub allow_background: bool,
}

impl Default for UiTreeRequest {
    fn default() -> Self {
        Self {
            max_depth: 12,
            max_nodes: 2_000,
            expected_pid: None,
            expected_window: None,
            expected_started_at: None,
            allow_background: false,
        }
    }
}

/// A bounded read of the menu/popup window a control just opened (#543). `owner` is the window
/// the action ran in; the popup must belong to the same process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PopupTreeRequest {
    pub expected_pid: u32,
    pub owner: WindowId,
    pub expected_started_at: Option<u64>,
    pub max_depth: u32,
    pub max_nodes: u32,
    /// The popup windows visible before the action. The read accepts only a candidate absent
    /// from this list, so a window that was already open is never installed as the one the
    /// action opened.
    pub before: Vec<WindowId>,
    /// How long to wait for the popup to appear. One bounded wait, never a retry loop.
    pub wait: Duration,
}

impl PopupTreeRequest {
    pub fn new(expected_pid: u32, owner: WindowId, max_depth: u32, max_nodes: u32) -> Self {
        Self {
            expected_pid,
            owner,
            expected_started_at: None,
            max_depth,
            max_nodes,
            before: Vec::new(),
            wait: Duration::from_millis(500),
        }
    }
}

/// The popup windows of `expected_pid` visible now, sampled before an action so the read after
/// it can tell a newly opened menu from one that was already there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PopupWindowRequest {
    pub expected_pid: u32,
    pub owner: WindowId,
    pub expected_started_at: Option<u64>,
}

impl PopupWindowRequest {
    pub fn new(expected_pid: u32, owner: WindowId) -> Self {
        Self {
            expected_pid,
            owner,
            expected_started_at: None,
        }
    }
}

/// The one popup window found, and the tree read from it.
#[derive(Debug, Clone, PartialEq)]
pub struct PopupTree {
    pub window: WindowId,
    pub root: UiNode,
}

/// Which window a platform read may use after the foreground check (#418).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadSource {
    /// The foreground window itself, when it belongs to the expected app.
    Foreground,
    /// The window the capture bound to, read while Tweakie's own panel is in front.
    Bound(WindowId),
}

/// Choose the window an accessibility read may use. Pure so the Windows and macOS gates share one
/// decision and test it without an OS (#418):
///
/// - a denied foreground is refused;
/// - Tweakie itself is allowed only through a valid capture binding (`expected_pid` and
///   `expected_window`), so the panel does not block a read of what the user was looking at;
/// - any other app must be the expected one, keeping #240's rule that switching away stops a read.
pub fn read_source(
    exclusion: Exclusion,
    foreground_pid: u32,
    expected_pid: Option<u32>,
    expected_window: Option<WindowId>,
    operation: &'static str,
) -> Result<ReadSource> {
    match exclusion {
        Exclusion::Denied => Err(DriverError::Os {
            operation,
            message: "the foreground app is excluded".into(),
        }),
        Exclusion::SelfPanel => match (expected_pid, expected_window) {
            (Some(_), Some(window)) => Ok(ReadSource::Bound(window)),
            _ => Err(DriverError::Skipped {
                operation,
                message: "the foreground app is Tweakie and the read has no window binding".into(),
            }),
        },
        Exclusion::Allowed => match expected_pid {
            Some(expected) if expected != foreground_pid => Err(DriverError::Os {
                operation,
                message: "the foreground app changed before the accessibility read".into(),
            }),
            _ => Ok(ReadSource::Foreground),
        },
    }
}

/// One accessibility element. Roles are normalized so shared code does not branch on AX vs UIA
/// names; the platform's own name is kept in `platform_role`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UiNode {
    pub role: UiRole,
    pub platform_role: String,
    pub name: Option<String>,
    pub value: Option<String>,
    /// Bounds as fractions of the display, origin top-left.
    pub bounds: Option<Rect>,
    pub focused: bool,
    pub enabled: bool,
    /// Platform identity within this window, when the element has one (P5). It is opaque and
    /// only meaningful inside the snapshot that read this tree; `None` means the platform exposes
    /// no identity and the node cannot be addressed by reference.
    pub id: Option<NodeId>,
    /// `id` is a positional fallback rather than a platform identity. A fallback names this
    /// read's tree shape, not the element: a later read must not treat it as stable.
    pub id_is_fallback: bool,
    /// Semantic actions the platform's accessibility patterns report for this node. Probed only
    /// for interactive roles, once per snapshot, within the tree-read budget. Empty means
    /// unknown or unprobed, never "unsupported".
    pub actions: Vec<NodeActionKind>,
    /// The state the same patterns report. Read only for interactive roles, once per snapshot,
    /// within the tree-read budget; an absent field is unknown.
    pub state: NodeState,
    /// The walk stopped at a depth, node or time bound before this element's subtree was
    /// complete. An untruncated tree has this `false` on every node.
    pub truncated: bool,
    pub children: Vec<UiNode>,
}

// ---- text caret types ------------------------------------------------------------------

/// What to read through [`OsDriver::text_caret`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaretRequest {
    /// The process the focused element must belong to. A read without it is unbound and must
    /// return `Ok(None)`: another app may be focused by the time a worker runs.
    pub expected_pid: Option<u32>,
    /// The most characters of the current line to return. A driver clamps this to its own bound.
    pub max_line_chars: u32,
}

impl Default for CaretRequest {
    fn default() -> Self {
        Self {
            expected_pid: None,
            max_line_chars: 300,
        }
    }
}

/// A text control's caret position and line window. Lines and columns are 1-based.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TextCaret {
    /// The caret's line, when the bounded read of the text before it reached the document start.
    pub line: Option<u32>,
    /// The caret's column in characters, when the bounded read reached the line start.
    pub column: Option<u32>,
    /// The current line without its line terminator, capped at the requested length. `None` for
    /// a blank line.
    pub line_text: Option<String>,
    /// The line was longer than the requested cap; `line_text` is its prefix.
    pub truncated: bool,
    /// Fields the provider failed to read. They are also absent from `line`, `column` and
    /// `line_text`, so a caller can distinguish a provider error from an over-cap read instead of
    /// explaining both as a size limit.
    pub unread: Vec<CaretField>,
}

/// One field of [`TextCaret`] that a provider failed to read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaretField {
    Line,
    Column,
    LineText,
}

// ---- document text types ---------------------------------------------------------------

/// What to read through [`OsDriver::document_text`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DocumentTextRequest {
    /// The captured process. A read without it is unbound and must return `Ok(None)`.
    pub expected_pid: u32,
    /// The captured window, so the read may continue while Tweakie's own panel is frontmost.
    pub expected_window: Option<WindowId>,
    /// The process creation stamp sampled with the window.
    pub expected_started_at: Option<u64>,
    /// The most characters of the document to return; a driver clamps it to its own bound.
    pub max_chars: u32,
    /// Read the document's end instead of its start: a screen read's newest text is at the end,
    /// so a long document keeps its last characters rather than its first. The result's
    /// `document_from_end` says whether the driver could honour it.
    pub from_end: bool,
    /// How long the caller can wait. A driver that walks a tree stops at this deadline and
    /// returns what it has; `None` lets the driver use its own bound.
    pub time_limit: Option<Duration>,
}

/// One bounded accessibility read of a captured window's focused document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocumentText {
    /// Why the read returned or refused text. Only [`DocumentTextMode::Text`] carries values.
    pub mode: DocumentTextMode,
    /// The current selection, when the focused document has one.
    pub selection: Option<String>,
    /// The selection continued past the requested bound; `selection` is its prefix.
    pub selection_truncated: bool,
    /// Up to the requested characters of the document from its start, or its end when
    /// `document_from_end` is set.
    pub document: Option<String>,
    /// More of the document lies beyond the window: after it for a head read, before it for a
    /// tail read.
    pub document_truncated: bool,
    /// `document` is the document's end rather than its start. False when the driver read from
    /// the head or could not prove the window reaches the end, including when it could not
    /// honour a `from_end` request; the caller must only report a tail anchor for a window that
    /// really came from the end.
    pub document_from_end: bool,
}

/// What the accessibility read found on the focused element.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocumentTextMode {
    /// The focused element exposes a text pattern; values are in [`DocumentText`].
    Text,
    /// The captured window exposes no document with a text pattern.
    NoPattern,
    /// A password field has keyboard focus inside the captured window; nothing was read.
    Password,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum UiRole {
    Window,
    Button,
    TextField,
    StaticText,
    Link,
    List,
    ListItem,
    Menu,
    MenuItem,
    CheckBox,
    RadioButton,
    ComboBox,
    Image,
    Group,
    Document,
    #[default]
    Unknown,
}

impl UiRole {
    /// Roles worth probing for semantic actions. A node outside this set reports no actions
    /// because it was not probed, which is not a claim that it supports none.
    pub fn is_interactive(self) -> bool {
        matches!(
            self,
            Self::Button
                | Self::TextField
                | Self::Link
                | Self::List
                | Self::ListItem
                | Self::Menu
                | Self::MenuItem
                | Self::CheckBox
                | Self::RadioButton
                | Self::ComboBox
                // A document accepts text and often scrolls: probing it is what lets `type`
                // prove the node takes input before anything is focused.
                | Self::Document
        )
    }
}

/// One semantic action a node's accessibility patterns advertise. Metadata only: it does not
/// grant the action, which still goes through policy, Guard and the engine ladder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NodeActionKind {
    Invoke,
    Value,
    Toggle,
    Select,
    Expand,
    Collapse,
    Scroll,
    /// The node takes text input (UI Automation TextPattern). Advertised only, never executed
    /// here: `type` focuses the node and sends text through the platform input path.
    Text,
}

impl NodeActionKind {
    /// The short code used in snapshot lines and diagnostics.
    pub fn code(self) -> &'static str {
        match self {
            Self::Invoke => "invoke",
            Self::Value => "value",
            Self::Toggle => "toggle",
            Self::Select => "select",
            Self::Expand => "expand",
            Self::Collapse => "collapse",
            Self::Scroll => "scroll",
            Self::Text => "text",
        }
    }

    /// The `desktop.act` verb this capability answers, when one does. `Value` answers
    /// `set-value`.
    pub fn verb(self) -> Option<contracts::NodeVerb> {
        match self {
            Self::Invoke => Some(contracts::NodeVerb::Invoke),
            Self::Value => Some(contracts::NodeVerb::SetValue),
            Self::Toggle => Some(contracts::NodeVerb::Toggle),
            Self::Select => Some(contracts::NodeVerb::Select),
            Self::Expand => Some(contracts::NodeVerb::Expand),
            Self::Collapse => Some(contracts::NodeVerb::Collapse),
            Self::Scroll => Some(contracts::NodeVerb::Scroll),
            Self::Text => Some(contracts::NodeVerb::Type),
        }
    }
}

/// The state a node's accessibility patterns report. Every field is `None` when the provider
/// does not expose the corresponding pattern, the read failed, or the deadline cut it short:
/// unknown is never reported as a default value.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NodeState {
    /// SelectionItem pattern: whether the node is selected.
    pub selected: Option<bool>,
    /// ExpandCollapse pattern: the node's expansion state.
    pub expanded: Option<ExpandedState>,
    /// Toggle pattern: the node's toggle state.
    pub toggled: Option<ToggleState>,
    /// Value pattern: the node's value, capped at [`ACTION_VALUE_READ_CAP`] characters. A text
    /// field's value is also carried in [`UiNode::value`], which is what snapshots render.
    pub value: Option<String>,
}

/// The expansion state an ExpandCollapse pattern reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExpandedState {
    Expanded,
    Collapsed,
    PartiallyExpanded,
    /// The node has no children to expand.
    Leaf,
}

impl ExpandedState {
    /// The short code used in snapshot lines and diagnostics.
    pub fn code(self) -> &'static str {
        match self {
            Self::Expanded => "expanded",
            Self::Collapsed => "collapsed",
            Self::PartiallyExpanded => "partially-expanded",
            Self::Leaf => "leaf",
        }
    }
}

/// The toggle state a Toggle pattern reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToggleState {
    On,
    Off,
    Indeterminate,
}

impl ToggleState {
    /// The short code used in snapshot lines and diagnostics.
    pub fn code(self) -> &'static str {
        match self {
            Self::On => "on",
            Self::Off => "off",
            Self::Indeterminate => "indeterminate",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

// ---- input types -----------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub enum InputAction {
    /// Click at a point given as fractions of `display`.
    Click {
        display: DisplayId,
        x: f64,
        y: f64,
        button: MouseButton,
        count: u8,
    },
    /// Type text into the focused element.
    TypeText(String),
    /// Press a key combination.
    KeyPress { key: Key, modifiers: Modifiers },
    /// Scroll at the cursor, in lines.
    Scroll { dx: i32, dy: i32 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

// ---- quiet node actions (P6) -----------------------------------------------------------

/// What to do to one accessibility node. Every variant but `Type` acts through the node's
/// platform pattern; `Type` focuses the node and sends text as input.
#[derive(Clone, PartialEq, Eq)]
pub enum NodeAction {
    /// Activate the node (UI Automation InvokePattern, AX `AXPress`).
    Invoke,
    /// Set the node's value (UI Automation ValuePattern, AX `AXValue`).
    SetValue(String),
    /// Flip the node's toggle state (UI Automation TogglePattern).
    Toggle,
    /// Select the node (UI Automation SelectionItemPattern).
    Select,
    /// Expand the node (UI Automation ExpandCollapsePattern).
    Expand,
    /// Collapse the node (UI Automation ExpandCollapsePattern).
    Collapse,
    /// Move the container's viewport one bounded page in a direction (UI Automation
    /// ScrollPattern). The amount is the platform's large increment; arbitrary pixel scrolling is
    /// not part of this action.
    Scroll(ScrollDirection),
    /// Bring a named node of this container into view. Windows asks the node's scroll-item
    /// pattern first; when the node has none, or the container's subtree does not hold it, the
    /// container's own scroll pattern moves one page in `direction`. The name is matched inside
    /// the container's accessible subtree, including nodes outside the viewport, through
    /// [`snapshot_name`] on both sides; `role` narrows the match to a node the snapshot text
    /// would print with that role.
    ScrollTo {
        name: String,
        role: Option<String>,
        direction: ScrollDirection,
    },
    /// Focus the node and send `text` as keystroke input. Changes focus and types; it never
    /// writes the clipboard, and its payload is kept out of every `Debug` rendering.
    Type(String),
    /// Focus the node and paste `text`. The driver saves the user's text clipboard first — a
    /// clipboard holding anything else is refused untouched — writes the text, sends the paste
    /// chord, and restores the saved clipboard. The payload is kept out of every `Debug`
    /// rendering.
    Paste(String),
    /// Focus the node and send it one allowlisted key. The key is a closed set, so no chord or
    /// macro can be expressed through this action.
    Key(NodeKey),
}

/// The keys `desktop.act` may send: navigation and editing keys that act on the focused control
/// without forming a chord. The list is closed; a name outside it is never mapped to a virtual
/// key by guesswork.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NodeKey {
    Enter,
    Escape,
    Tab,
    Backspace,
    ArrowUp,
    ArrowDown,
    ArrowLeft,
    ArrowRight,
}

impl NodeKey {
    /// Every allowed key, in the order the action's schema lists them.
    pub const ALL: [Self; 8] = [
        Self::Enter,
        Self::Escape,
        Self::Tab,
        Self::Backspace,
        Self::ArrowUp,
        Self::ArrowDown,
        Self::ArrowLeft,
        Self::ArrowRight,
    ];

    /// The key's model-facing name.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Enter => "enter",
            Self::Escape => "escape",
            Self::Tab => "tab",
            Self::Backspace => "backspace",
            Self::ArrowUp => "up",
            Self::ArrowDown => "down",
            Self::ArrowLeft => "left",
            Self::ArrowRight => "right",
        }
    }

    /// The allowed key `name` names, or `None` when it names none of them.
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|key| key.as_str() == name)
    }
}

impl fmt::Debug for NodeAction {
    /// The typed text is a payload the record must never carry, so it is redacted even when a
    /// caller formats a request for a log or an error.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invoke => f.write_str("Invoke"),
            Self::SetValue(value) => write!(f, "SetValue({value:?})"),
            Self::Toggle => f.write_str("Toggle"),
            Self::Select => f.write_str("Select"),
            Self::Expand => f.write_str("Expand"),
            Self::Collapse => f.write_str("Collapse"),
            Self::Scroll(direction) => write!(f, "Scroll({})", direction.as_str()),
            Self::ScrollTo {
                name,
                role,
                direction,
            } => write!(
                f,
                "ScrollTo {{ name: {name:?}, role: {role:?}, direction: {} }}",
                direction.as_str()
            ),
            Self::Type(_) => f.write_str("Type(<redacted>)"),
            Self::Paste(_) => f.write_str("Paste(<redacted>)"),
            Self::Key(key) => write!(f, "Key({})", key.as_str()),
        }
    }
}

/// The direction a scroll moves a container's viewport.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ScrollDirection {
    Up,
    Down,
    Left,
    Right,
}

impl ScrollDirection {
    /// The four directions, in the order the action's schema lists them.
    pub const ALL: [Self; 4] = [Self::Up, Self::Down, Self::Left, Self::Right];

    /// The direction's model-facing name.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Up => "up",
            Self::Down => "down",
            Self::Left => "left",
            Self::Right => "right",
        }
    }

    /// The direction `name` names, or `None` when it names none of them.
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|known| known.as_str() == name)
    }
}

/// The name cap the snapshot text renders: a provider name past this reaches the model as a
/// clipped prefix, so the scroll-to verbs compare names through [`snapshot_name`].
pub const SNAPSHOT_NAME_CHARS: usize = 160;

/// The form of a provider name the snapshot text renders: trimmed and clipped to
/// [`SNAPSHOT_NAME_CHARS`]. The scroll-to verbs compare both the live name and the request
/// through this form, so a request copied from the snapshot matches the node that produced it
/// even when the live name carries surrounding whitespace or exceeds the display cap.
pub fn snapshot_name(name: &str) -> &str {
    let trimmed = name.trim();
    match trimmed.char_indices().nth(SNAPSHOT_NAME_CHARS) {
        Some((end, _)) => &trimmed[..end],
        None => trimmed,
    }
}

/// The name as the snapshot text renders it: debug-escaped and clipped to
/// [`SNAPSHOT_NAME_CHARS`] escaped characters, without the clipping marker.
fn rendered_name(name: &str) -> String {
    let mut out = String::new();
    let mut emitted = 0;
    for character in name.chars() {
        // The snapshot renderer escapes through `str::escape_debug`, which escapes a double quote
        // and leaves a single quote; `char::escape_debug` does the opposite.
        let escaped = match character {
            '"' => "\\\"".to_string(),
            '\'' => "'".to_string(),
            _ => character.escape_debug().to_string(),
        };
        let width = escaped.chars().count();
        // A source character's escape is atomic: never emit half of `\u{1b}`.
        if emitted + width > SNAPSHOT_NAME_CHARS {
            break;
        }
        out.push_str(&escaped);
        emitted += width;
    }
    out
}

/// Whether a live accessible name is `requested`, accepting the raw name and the escaped form the
/// snapshot text prints (with or without the clipping marker). A request copied verbatim from a
/// snapshot line round-trips through this rule; one the model unescaped matches as-is.
pub fn snapshot_name_matches(live: &str, requested: &str) -> bool {
    let live = snapshot_name(live);
    let requested = requested.trim();
    let clipped = snapshot_name(requested);
    if live == requested || live == clipped {
        return true;
    }
    let escaped = rendered_name(live);
    if requested == escaped || clipped == escaped {
        return true;
    }
    let with_marker = format!("{escaped}…");
    requested == with_marker || clipped == with_marker
}

/// One quiet action on a node of the current snapshot. The expected process and window are the
/// ones the snapshot was read under: a focus change between the read and the act refuses the
/// call instead of acting on whatever is foreground now.
#[derive(Debug, Clone, PartialEq)]
pub struct NodeActionRequest {
    pub reference: NodeRef,
    pub expected_pid: u32,
    pub expected_window: Option<WindowId>,
    pub action: NodeAction,
    /// The depth and node bounds the snapshot was read with. The action walk mirrors them, so a
    /// node the read never labelled cannot claim the identity.
    pub max_depth: u32,
    pub max_nodes: u32,
    /// The target's state in the snapshot the decision was made from. Present only for a
    /// background action: the driver re-reads the node after locating it and refuses on any
    /// difference. `None` leaves the inline behaviour, which was decided against the live tree.
    pub expected: Option<NodeExpectation>,
    /// The process creation stamp sampled with the snapshot. A different stamp at action time
    /// means the pid was reused, so the action is refused before it runs.
    pub expected_started_at: Option<u64>,
    /// The action runs while another window may be in front. The driver never focuses or raises
    /// the target; the flag only selects the conflict checks.
    pub background: bool,
}

/// The target facts a background action was decided from. A facet the snapshot left unknown
/// (for example a provider that reports no selection) is not compared, never treated as absent.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NodeExpectation {
    /// The role the snapshot recorded; it selects the same value read the snapshot used.
    pub role: UiRole,
    pub enabled: bool,
    pub state: NodeState,
}

/// What the driver observed about the target after a quiet action. A facet is `None` when the
/// read failed or ran out of budget: unknown is not absent, and never a default.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NodeObservation {
    /// The target was still present. `Some(false)` only when the bound window is known gone.
    pub target_present: Option<bool>,
    /// The bound window still existed when the observation ran.
    pub window_exists: Option<bool>,
    /// The target held keyboard focus after the action.
    pub focused: Option<bool>,
    /// The target's value after the action, bounded by [`ACTION_VALUE_READ_CAP`], or by
    /// [`MAX_INPUT_TEXT_CHARS`] for a `type`, whose verification window must cover its own
    /// request. Read only for a value write or a type; `None` is unknown, never an empty value.
    pub value: Option<String>,
    /// The target's selection state after the action. Read only for `select`.
    pub selected: Option<bool>,
    /// The target's expansion state after the action. Read only for `expand` and `collapse`.
    pub expanded: Option<ExpandedState>,
    /// The target's toggle state after the action. Read only for `toggle`.
    pub toggled: Option<ToggleState>,
}

/// What the platform accepted and observed. `dispatched` means the OS accepted the call;
/// `observed_value` is a bounded re-read of the node's value afterwards, when the pattern
/// exposes one; `state` and `observation` are the target node's own re-read facts. An absent
/// observation is not evidence of failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeActionResult {
    pub dispatched: bool,
    pub observed_value: Option<String>,
    /// The target's value read immediately before an input verb sent keys, bounded by
    /// [`MAX_INPUT_TEXT_CHARS`] rather than [`ACTION_VALUE_READ_CAP`], so the verification window
    /// covers everything the verb could have sent. A snapshot omits an empty value, so only this
    /// read can tell an empty field from an unreadable one; a caller comparing it with the after
    /// read knows the text changed. `None` for every other verb and when the read failed.
    pub value_before: Option<String>,
    /// The target node's state after the action. Only facets the caller consumes are read, and
    /// only from the target element — never a tree re-read or a screenshot. A `set-value` reads
    /// back its value and reports it here as well as in `observed_value`; an `invoke` reads no
    /// state facet because it has no generic postcondition. A failed read leaves its facet
    /// unknown.
    pub state: NodeState,
    /// Whether the target and its window were still there, and whether it held focus.
    pub observation: NodeObservation,
    /// What a `paste` did to the user's clipboard. `None` for every other verb, and when the
    /// action stopped before it touched the clipboard.
    pub clipboard: Option<ClipboardOutcome>,
}

/// A clipboard write's outcome, so the caller can report the effect and an unrecovered original
/// without guessing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClipboardOutcome {
    /// The clipboard was replaced with the requested text for the paste.
    pub changed: bool,
    /// The saved clipboard content was written back. `Some(false)` means the restore did not
    /// happen and the clipboard is not what it was before the action.
    pub restored: Option<bool>,
    /// The target had not read the pasted text by the bounded wait, so the clipboard was left
    /// holding it rather than replaced under a target that may paste it later. Implies
    /// `restored == Some(false)`.
    pub left_for_target: bool,
}

/// The most characters a driver reads back after a `set-value`. The observation is verbatim up
/// to this cap (never normalized), so a caller comparing it with the requested value knows that
/// an observation shorter than the cap is complete and one at the cap may be a prefix.
pub const ACTION_VALUE_READ_CAP: usize = 2_048;

/// The most characters one `type` may send, and the widest read its before/after verification
/// uses. The two bounds are one number on purpose: a typed string longer than the read window
/// could never be found in it, so a type that would always stay unverifiable is refused at the
/// request instead. A field already longer than this window can still hide the text past it,
/// which stays an honest undecided, never a claim that nothing changed.
pub const MAX_INPUT_TEXT_CHARS: usize = 4_096;

// ---- hotkey types ----------------------------------------------------------------------

/// Platform-neutral key. Drivers map it to virtual-key codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Key {
    /// An ASCII letter, uppercase ('A'..='Z').
    Letter(char),
    /// A digit ('0'..='9').
    Digit(char),
    Space,
    Enter,
    Escape,
    Tab,
    Backspace,
    /// The key left of 1 on US layouts (` / ~).
    Grave,
    ArrowUp,
    ArrowDown,
    ArrowLeft,
    ArrowRight,
    F(u8),
}

/// Physical modifier keys. `alt` is ⌥ on macOS. Shared code picks per-platform defaults
/// (⌃⌥T on macOS, Ctrl+Alt+T on Windows); drivers register exactly what they are given.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct Modifiers {
    pub control: bool,
    pub alt: bool,
    pub shift: bool,
    /// ⌘ on macOS, the Windows key on Windows.
    pub meta: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct HotKey {
    pub key: Key,
    pub modifiers: Modifiers,
}

impl fmt::Display for HotKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let m = self.modifiers;
        let mut parts: Vec<String> = Vec::new();
        if m.control {
            parts.push("Ctrl".into());
        }
        if m.alt {
            parts.push("Alt".into());
        }
        if m.shift {
            parts.push("Shift".into());
        }
        if m.meta {
            parts.push("Meta".into());
        }
        parts.push(match self.key {
            Key::Letter(c) | Key::Digit(c) => c.to_string(),
            Key::F(n) => format!("F{n}"),
            Key::Grave => "`".into(),
            other => format!("{other:?}"),
        });
        f.write_str(&parts.join("+"))
    }
}

pub type HotKeyCallback = Arc<dyn Fn() + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct HotKeyId(pub u32);

// ---- attention types -------------------------------------------------------------------

/// One input event seen by [`OsDriver::watch_input`]. `at` is when it happened, not when it was
/// reported: naming the element under a click can take a while.
#[derive(Debug, Clone, PartialEq)]
pub enum InputEvent {
    /// A mouse-button press, at a point given as fractions of `display`.
    Click {
        at: std::time::SystemTime,
        display: DisplayId,
        x: f64,
        y: f64,
        /// The accessibility element under the point ("AXButton \"Next\""), when known.
        element: Option<String>,
        /// The app whose window was under the point when the click happened.
        app: Option<AppRef>,
    },
    /// A scroll-wheel or trackpad scroll.
    Scroll {
        at: std::time::SystemTime,
        display: DisplayId,
        /// The app whose window was under the pointer when the scroll happened.
        app: Option<AppRef>,
    },
}

/// The app an [`InputEvent`] belonged to, read when it happened rather than when it is reported.
/// Naming the element under a click can take long enough for the user to switch back to another
/// app, so the frontmost app at report time cannot tell whose input this was (#164).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AppRef {
    /// The stable id: bundle id on macOS, executable path on Windows.
    pub id: Option<String>,
    /// The display name, used for labels and focus-change detection but never for access.
    pub name: Option<String>,
    pub pid: Option<u32>,
}

impl From<&FocusedApp> for AppRef {
    fn from(app: &FocusedApp) -> Self {
        Self {
            id: app.id.clone(),
            name: app.name.clone(),
            pid: app.pid,
        }
    }
}

pub type InputEventCallback = Arc<dyn Fn(InputEvent) + Send + Sync>;

/// Called while the pointer moves. It carries no point: it is a wake-up for a caller that reads
/// the cursor itself, so a moving pointer never costs a query the caller did not ask for.
pub type MotionCallback = Arc<dyn Fn() + Send + Sync>;

/// Called when another window becomes the frontmost one. It carries that app's pid, or `None`
/// when the platform could not name it; it carries no content, so a caller reads what it needs
/// from [`OsDriver::focused_app`] only when it cares about the change.
pub type FocusCallback = Arc<dyn Fn(Option<u32>) + Send + Sync>;

/// Called when the window geometry a caller reads with [`OsDriver::visible_windows`] may have
/// changed. It carries no geometry: it is a wake-up, so no window list is built unless the
/// caller reads it.
pub type GeometryCallback = Arc<dyn Fn() + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WatchId(pub u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PauseReason {
    /// A password field (or another app) turned on Secure Event Input.
    SecureInput,
    /// The screen is locked or the session is not on the console.
    ScreenLocked,
}

// ---- network types ---------------------------------------------------------------------

/// The OS's HTTP(S) proxy servers. A field is `None` when that proxy is off.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SystemProxy {
    pub https: Option<ProxyServer>,
    pub http: Option<ProxyServer>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxyServer {
    pub host: String,
    pub port: u16,
}

// ---- fallback driver -------------------------------------------------------------------

/// Driver for platforms with no implementation: every operation is [`DriverError::Unsupported`].
/// Lets shared code and the probe build and run anywhere (CI runs on Linux).
#[derive(Debug, Default)]
pub struct UnsupportedDriver;

impl OsDriver for UnsupportedDriver {
    fn platform(&self) -> Platform {
        Platform::current()
    }
    fn permissions(&self) -> Vec<PermissionStatus> {
        Vec::new()
    }
    fn request_permission(&self, _: Permission) -> Result<()> {
        Err(DriverError::unsupported(
            "request_permission",
            self.platform(),
        ))
    }
    fn focused_app(&self) -> Result<FocusedApp> {
        Err(DriverError::unsupported("focused_app", self.platform()))
    }
    fn selected_text(&self, _: Option<&FocusedApp>) -> Result<Option<String>> {
        Err(DriverError::unsupported("selected_text", self.platform()))
    }
    fn browser_url(&self, _: &FocusedApp) -> Result<Option<String>> {
        Err(DriverError::unsupported("browser_url", self.platform()))
    }
    fn cursor(&self) -> Result<CursorPosition> {
        Err(DriverError::unsupported("cursor", self.platform()))
    }
    fn screenshot(&self, _: &ScreenshotRequest) -> Result<Screenshot> {
        Err(DriverError::unsupported("screenshot", self.platform()))
    }
    fn ui_tree(&self, _: &UiTreeRequest) -> Result<UiNode> {
        Err(DriverError::unsupported("ui_tree", self.platform()))
    }
    fn perform(&self, _: &InputAction) -> Result<()> {
        Err(DriverError::unsupported("perform", self.platform()))
    }
    fn register_hotkey(&self, _: HotKey, _: HotKeyCallback) -> Result<HotKeyId> {
        Err(DriverError::unsupported("register_hotkey", self.platform()))
    }
    fn unregister_hotkey(&self, _: HotKeyId) -> Result<()> {
        Ok(())
    }
    fn secret_get(&self, _: &str) -> Result<Option<String>> {
        Err(DriverError::unsupported("secret_get", self.platform()))
    }
    fn secret_set(&self, _: &str, _: &str) -> Result<()> {
        Err(DriverError::unsupported("secret_set", self.platform()))
    }
    fn secret_delete(&self, _: &str) -> Result<()> {
        Err(DriverError::unsupported("secret_delete", self.platform()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_snapshot_name_is_trimmed_and_clipped_to_the_rendered_cap() {
        assert_eq!(snapshot_name("  Fixture target  "), "Fixture target");
        let long = "中".repeat(SNAPSHOT_NAME_CHARS + 50);
        let clipped = snapshot_name(&long);
        assert_eq!(clipped.chars().count(), SNAPSHOT_NAME_CHARS);
        // A request copied from the clipped snapshot line, marker included, compares through the
        // same form and still matches the live name's clipped prefix.
        assert_eq!(snapshot_name(&format!("{long}…")), snapshot_name(&long));
    }

    #[test]
    fn a_snapshot_name_matches_the_escaped_form_the_text_prints() {
        let live = "Say \"hi\" it's\nnext\tstop";
        assert!(snapshot_name_matches(live, live));
        assert!(snapshot_name_matches(
            live,
            "Say \\\"hi\\\" it's\\nnext\\tstop"
        ));
        assert!(!snapshot_name_matches(live, "Say \\'hi\\' it\\'s"));
        assert!(!snapshot_name_matches(live, "Say hi"));
        // A clipped escaped name matches with or without the marker.
        let long = format!("{} trailing", "a".repeat(SNAPSHOT_NAME_CHARS - 5));
        let escaped = rendered_name(&long);
        assert!(snapshot_name_matches(&long, &escaped));
        assert!(snapshot_name_matches(&long, &format!("{escaped}…")));
    }

    #[test]
    fn hotkey_display() {
        let h = HotKey {
            key: Key::Letter('T'),
            modifiers: Modifiers {
                control: true,
                alt: true,
                ..Default::default()
            },
        };
        assert_eq!(h.to_string(), "Ctrl+Alt+T");
    }

    #[test]
    fn each_capability_names_the_verb_it_answers() {
        assert_eq!(
            NodeActionKind::Invoke.verb(),
            Some(contracts::NodeVerb::Invoke)
        );
        assert_eq!(
            NodeActionKind::Value.verb(),
            Some(contracts::NodeVerb::SetValue)
        );
        assert_eq!(
            NodeActionKind::Toggle.verb(),
            Some(contracts::NodeVerb::Toggle)
        );
        assert_eq!(
            NodeActionKind::Select.verb(),
            Some(contracts::NodeVerb::Select)
        );
        assert_eq!(
            NodeActionKind::Expand.verb(),
            Some(contracts::NodeVerb::Expand)
        );
        assert_eq!(
            NodeActionKind::Collapse.verb(),
            Some(contracts::NodeVerb::Collapse)
        );
        assert_eq!(
            NodeActionKind::Scroll.verb(),
            Some(contracts::NodeVerb::Scroll)
        );
    }

    #[test]
    fn every_scroll_direction_round_trips_its_name() {
        for direction in ScrollDirection::ALL {
            assert_eq!(ScrollDirection::parse(direction.as_str()), Some(direction));
        }
        assert_eq!(ScrollDirection::parse("diagonal"), None);
        assert_eq!(ScrollDirection::parse(""), None);
    }

    #[test]
    fn error_messages_are_short_notes() {
        assert_eq!(
            DriverError::PermissionDenied(Permission::Accessibility).to_string(),
            "Accessibility off"
        );
        assert_eq!(
            DriverError::unsupported("screenshot", Platform::Windows).to_string(),
            "screenshot is not supported on Windows yet"
        );
    }

    #[test]
    fn driver_is_object_safe() {
        let d: Box<dyn OsDriver> = Box::new(UnsupportedDriver);
        assert!(matches!(
            d.focused_app(),
            Err(DriverError::Unsupported { .. })
        ));
    }

    fn app(id: Option<&str>, name: Option<&str>) -> FocusedApp {
        FocusedApp {
            id: id.map(str::to_owned),
            name: name.map(str::to_owned),
            ..Default::default()
        }
    }

    #[test]
    fn only_allowed_stable_ids_are_captured() {
        let policy = CapturePolicy::default();
        assert!(policy.is_excluded(&app(Some("com.apple.mail"), Some("Mail"))));
        assert!(policy.is_excluded(&app(None, Some("Mail"))));

        policy.set(vec![
            " COM.APPLE.MAIL ".into(),
            r" C:\Program Files\Bank\Bank.exe ".into(),
            "  ".into(),
        ]);
        assert!(!policy.is_excluded(&app(Some("com.apple.mail"), Some("Other"))));
        assert!(policy.is_excluded(&app(None, Some("Mail"))));
        assert!(!policy.is_excluded(&app(Some(r"c:\program files\bank\bank.exe"), None)));
        assert!(policy.is_excluded(&app(Some("com.apple.Safari"), Some("Mail"))));
        assert!(policy.is_excluded(&app(Some("   "), Some("com.apple.mail"))));
    }

    /// Windows reports executable paths with `\`; a `/` form of the same path still matches.
    #[cfg(target_os = "windows")]
    #[test]
    fn a_forward_slash_path_key_matches_the_reported_backslash_path() {
        let policy = CapturePolicy::default();
        policy.set(vec!["C:/Program Files/Bank/Bank.exe".into()]);
        assert!(!policy.is_excluded(&app(Some(r"c:\program files\bank\bank.exe"), None)));
    }

    #[test]
    fn only_real_policy_changes_bump_the_revision() {
        let policy = CapturePolicy::default();
        let initial = policy.revision();
        policy.set(vec![]);
        assert_eq!(policy.revision(), initial);
        policy.set(vec!["com.apple.mail".into()]);
        let allowed = policy.revision();
        assert!(allowed > initial);
        policy.set(vec![" COM.APPLE.MAIL ".into()]);
        assert_eq!(policy.revision(), allowed);
        policy.set(vec![]);
        assert!(policy.revision() > allowed);
        assert!(policy.is_excluded(&app(Some("com.apple.mail"), None)));
    }

    #[test]
    fn tweakie_is_excluded_even_when_its_id_is_allowed() {
        let policy = CapturePolicy::default();
        policy.set(vec!["app.tweakie".into()]);
        assert!(policy.is_excluded(&FocusedApp {
            id: Some("app.tweakie".into()),
            pid: Some(std::process::id()),
            ..Default::default()
        }));
    }

    #[test]
    fn exclusion_tells_self_from_denied() {
        let policy = CapturePolicy::default();
        policy.set(vec!["com.apple.mail".into()]);
        assert_eq!(
            policy.exclusion(&app(Some("com.apple.mail"), Some("Mail"))),
            Exclusion::Allowed
        );
        assert_eq!(
            policy.exclusion(&app(Some("com.apple.Safari"), Some("Safari"))),
            Exclusion::Denied
        );
        let own = FocusedApp {
            id: Some("com.apple.mail".into()),
            pid: Some(std::process::id()),
            ..Default::default()
        };
        assert_eq!(policy.exclusion(&own), Exclusion::SelfPanel);
        // The existing deny answer still covers every non-allowed case.
        assert!(policy.is_excluded(&own));
    }

    #[test]
    fn a_type_payload_never_reaches_a_debug_rendering() {
        let action = NodeAction::Type("private words".into());
        let rendered = format!("{action:?}");
        assert_eq!(rendered, "Type(<redacted>)");
        assert!(!rendered.contains("private"));
        let paste = NodeAction::Paste("private words".into());
        assert_eq!(format!("{paste:?}"), "Paste(<redacted>)");
        assert_eq!(format!("{:?}", NodeAction::Key(NodeKey::Tab)), "Key(tab)");
    }

    #[test]
    fn only_allowlisted_key_names_parse() {
        for key in NodeKey::ALL {
            assert_eq!(NodeKey::parse(key.as_str()), Some(key));
        }
        for name in ["ctrl+a", "alt+f4", "shift", "a", "f1", "space", "win"] {
            assert_eq!(NodeKey::parse(name), None, "{name}");
        }
    }

    #[test]
    fn read_source_allows_only_a_bound_window_while_tweakie_is_in_front() {
        let window = WindowId(7);
        assert_eq!(
            read_source(Exclusion::Allowed, 42, Some(42), None, "ui_tree"),
            Ok(ReadSource::Foreground)
        );
        assert!(matches!(
            read_source(Exclusion::Allowed, 42, Some(43), None, "ui_tree"),
            Err(DriverError::Os { .. })
        ));
        assert_eq!(
            read_source(Exclusion::SelfPanel, 1, Some(42), Some(window), "ui_tree"),
            Ok(ReadSource::Bound(window))
        );
        assert!(matches!(
            read_source(Exclusion::SelfPanel, 1, Some(42), None, "ui_tree"),
            Err(DriverError::Skipped { .. })
        ));
        assert!(matches!(
            read_source(Exclusion::Denied, 9, Some(42), Some(window), "ui_tree"),
            Err(DriverError::Os { .. })
        ));
    }
}
