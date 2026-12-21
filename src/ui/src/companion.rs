//! Desktop Companion UI Shell Coordinator (RFC #198, issue #206).
//!
//! Pure state and geometry coordinator bridging L4 (`BehaviorEngine`, `PresentationArbiter`,
//! `AttentionWorkingSet`) and the 3 non-activating Tauri companion surfaces (`avatar`, `bubble`,
//! `highlight`) plus the interactive `panel` (`RaisedChatbox`).
//!
//! All coordinate math, DPI logical/physical conversion, multi-monitor `work_area` clamping,
//! 4-way adaptive bubble placement, highlight bounding-box calculation, and 5-minute snooze
//! suppression live here as deterministic, off-screen-testable functions (Invariant 1).

use ambient_rt::api::{
    AnalysisResult, AttentionWorkingSet, BehaviorEngine, GeometrySnapshot, HighlightRequest,
    InteractionKind, PresentationArbiter, WindowFrame,
};
use contracts::{DockEdge, OutputGrade, PresentationCommand, ScreenRect};
use driver::Rect;
use rules::{DebounceRules, PersonaRules};
use serde::{Deserialize, Serialize};

pub const AVATAR: &str = "avatar";
pub const BUBBLE: &str = "bubble";
pub const HIGHLIGHT: &str = "highlight";

pub const AVATAR_SIZE: (f64, f64) = (72.0, 72.0);
pub const BUBBLE_SIZE: (f64, f64) = (280.0, 120.0);
pub const BUBBLE_GAP: f64 = 10.0;
pub const HIGHLIGHT_MARGIN: f64 = 8.0;
pub const HIGHLIGHT_LABEL_HEIGHT: f64 = 24.0;
/// Default snooze duration when the user clicks "Snooze" on a bubble: 5 minutes (300,000 ms).
pub const SNOOZE_DURATION_MS: u64 = 300_000;
/// Distance threshold (in logical points) above which the cat runs/bounds instead of walking.
pub const RUN_DISTANCE_THRESHOLD: f64 = 150.0;
/// Duration of the `"walking"` / `"running"` state on a coordinator step before live motion settles.
const MOVE_ANIMATION_MS: u64 = 650;
/// Duration of the `"curious"` glance animation on focus switch.
const FOCUS_GLANCE_MS: u64 = 1_200;
/// Duration of the subtle reaction when the user interacts (clicks/scrolls).
const INTERACTION_PULSE_MS: u64 = 900;
/// How long a panel input, click or scroll keeps the chatbox attended after the last event.
const CHATBOX_INPUT_GRACE_MS: u64 = 1_200;
/// Undisturbed idle duration before the cat curls up to nap.
const NAP_IDLE_AFTER_MS: u64 = 26_000;
/// Period of the idle fur-cleaning (grooming) cycle while awake and still.
const GROOM_CYCLE_PERIOD_MS: u64 = 14_000;
/// Idle offset within each period when the cat starts cleaning its fur.
const GROOM_CYCLE_START_MS: u64 = 7_500;
/// Duration of one fur-cleaning session within the idle cycle.
const GROOM_DURATION_MS: u64 = 4_200;
/// Minimum cross-display distance (logical points) that is worth a teleport instead of a run.
pub const TELEPORT_MIN_DISTANCE: f64 = 280.0;
/// How long the destination must stay stable before the cat commits to a teleport.
pub const TELEPORT_FOCUS_STABLE_MS: u64 = 220;
/// Minimum time between two teleports, so rapid display switching cannot make the cat blink.
pub const TELEPORT_COOLDOWN_MS: u64 = 2_000;
/// Departure animation: compress, poof and fade out at the drawn spot.
pub const TELEPORT_OUT_MS: u64 = 180;
/// Arrival animation: pop in, settle and show the landing ring.
pub const TELEPORT_IN_MS: u64 = 250;
/// A look toward the destination before the poof, also used while waiting for the cooldown.
pub const TELEPORT_LOOK_MS: u64 = 600;
/// Brief `curious` beat after arrival before ordinary idle upkeep owns the pose.
pub const TELEPORT_RECOVERY_MS: u64 = 450;

/// User actions emitted from the `bubble` surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BubbleAction {
    Dismiss,
    Snooze,
    Expand,
}

/// What put the text in the bubble. Expand treats the two differently: a proactive remark may
/// open a new conversation with the remark as its opening turn, while a finished answer already
/// belongs to the open conversation and must not be replayed as a fresh remark (F3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BubbleOrigin {
    /// The proactive path's own remark.
    #[default]
    Proactive,
    /// The summary of an answer the user just received.
    Answer,
}

/// Optional read-only highlight payload submitted to [`CompanionCoordinator::submit_analysis`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompanionHighlightInput {
    pub target: ScreenRect,
    pub label: Option<String>,
    pub ttl_ms: Option<u64>,
}

/// Analysis payload accepted from UI/runtime callers to drive `PresentationArbiter` surfaces.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompanionAnalysisInput {
    pub scene: Option<String>,
    pub grade: OutputGrade,
    pub text: Option<String>,
    pub persona: Option<String>,
    pub animation: Option<String>,
    pub duration_ms: Option<u64>,
    pub ttl_ms: Option<u64>,
    pub highlight: Option<CompanionHighlightInput>,
    pub escalation: Option<OutputGrade>,
}

impl CompanionAnalysisInput {
    /// Converts the IPC/runtime input into an [`AnalysisResult`] and optional [`OutputGrade`] escalation.
    pub fn into_analysis(self, default_scene: &str) -> (AnalysisResult, Option<OutputGrade>) {
        let scene = self
            .scene
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(default_scene);
        let mut result = AnalysisResult::of(scene, self.grade);
        result.text = self.text;
        result.persona = self.persona;
        result.animation = self.animation;
        if let Some(ms) = self.duration_ms {
            result.duration_ms = ms;
        }
        if let Some(ms) = self.ttl_ms {
            result.ttl_ms = ms;
        }
        result.highlight = self.highlight.map(|h| HighlightRequest {
            target: h.target,
            label: h.label,
            ttl_ms: h.ttl_ms.unwrap_or(result.ttl_ms),
        });
        (result, self.escalation)
    }
}

/// Snapshot sent to `avatar.html` on state changes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AvatarView {
    pub animation: String,
    pub dock: Option<DockEdge>,
    pub snoozed: bool,
    /// Horizontal facing direction: `1` = facing right, `-1` = facing left.
    pub facing: i8,
    /// Instantaneous movement speed in logical points/sec (`0` when stationary).
    pub speed: u32,
}

impl Default for AvatarView {
    fn default() -> Self {
        Self {
            animation: "idle".into(),
            dock: None,
            snoozed: false,
            facing: -1,
            speed: 0,
        }
    }
}

/// One interpolated locomotion frame produced by [`AvatarMotionController`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AvatarMotionFrame {
    pub pos: (f64, f64),
    pub moved: bool,
    pub gait: Option<&'static str>,
    pub facing: i8,
    pub speed: u32,
}

/// Continuous velocity-profiled locomotion controller for the desktop cat companion.
///
/// Replaces naive exponential snapping with smooth acceleration, steady walking/running cruise
/// speed, and soft arrival deceleration so the cat never teleports on frame 1 and its walk/run
/// leg stride matches actual movement across the desktop.
#[derive(Debug, Clone, Default)]
pub struct AvatarMotionController {
    current: Option<(f64, f64)>,
    target: Option<(f64, f64)>,
    velocity: (f64, f64),
    leg_total_dist: f64,
    facing: i8,
}

impl AvatarMotionController {
    pub fn new() -> Self {
        Self {
            current: None,
            target: None,
            velocity: (0.0, 0.0),
            leg_total_dist: 0.0,
            facing: -1,
        }
    }

    pub fn is_gliding(&self) -> bool {
        match (self.current, self.target) {
            (Some((cx, cy)), Some((tx, ty))) => {
                (tx - cx).hypot(ty - cy) > 0.5 || self.velocity.0.hypot(self.velocity.1) > 5.0
            }
            _ => false,
        }
    }

    /// Stops the current leg at `pos`: the displayed position becomes both the new current and
    /// target, so an in-flight walk settles here instead of continuing to a stale destination.
    pub fn settle_at(&mut self, pos: (f64, f64)) {
        self.current = Some(pos);
        self.target = Some(pos);
        self.velocity = (0.0, 0.0);
        self.leg_total_dist = 0.0;
    }

    /// Updates the target logical position and dock edge. Returns `true` if this was the initial
    /// placement (so the window should be positioned immediately without walking from `(0, 0)`).
    pub fn set_target(&mut self, target: (f64, f64), dock: Option<DockEdge>) -> bool {
        let Some((cx, cy)) = self.current else {
            self.current = Some(target);
            self.target = Some(target);
            self.velocity = (0.0, 0.0);
            self.leg_total_dist = 0.0;
            self.facing = default_facing_for_dock(dock, self.facing);
            return true;
        };
        let target_changed = self
            .target
            .is_none_or(|(tx, ty)| (target.0 - tx).hypot(target.1 - ty) > 0.5);
        if target_changed {
            let dx = target.0 - cx;
            let dy = target.1 - cy;
            let dist = dx.hypot(dy);
            self.target = Some(target);
            self.leg_total_dist = dist.max(self.leg_total_dist * 0.5);
            if dx.abs() > 2.0 {
                self.facing = if dx < 0.0 { -1 } else { 1 };
            } else {
                self.facing = default_facing_for_dock(dock, self.facing);
            }
        }
        false
    }

    /// Advances the cat's position by `dt_ms` milliseconds along a smooth acceleration -> cruise
    /// -> arrival deceleration curve.
    pub fn step(&mut self, dt_ms: u64) -> Option<AvatarMotionFrame> {
        let ((cx, cy), (tx, ty)) = (self.current?, self.target?);
        let dx = tx - cx;
        let dy = ty - cy;
        let dist = dx.hypot(dy);
        if dist <= 0.5 {
            let moved = (tx - cx).abs() > f64::EPSILON || (ty - cy).abs() > f64::EPSILON;
            self.current = Some((tx, ty));
            self.velocity = (0.0, 0.0);
            self.leg_total_dist = 0.0;
            return Some(AvatarMotionFrame {
                pos: (tx, ty),
                moved,
                gait: None,
                facing: self.facing,
                speed: 0,
            });
        }

        let dt = (dt_ms as f64 / 1000.0).clamp(0.004, 0.050);
        if dx.abs() > 1.5 {
            self.facing = if dx < 0.0 { -1 } else { 1 };
        }

        // Choose natural walk vs run cruise speed based on total stride distance.
        let cruise_speed = if self.leg_total_dist >= RUN_DISTANCE_THRESHOLD {
            (self.leg_total_dist * 1.15).clamp(400.0, 680.0)
        } else {
            (self.leg_total_dist * 2.2).clamp(170.0, 275.0)
        };

        // Smooth square-root braking inside the last 52 logical points so arrival is gentle.
        let brake_radius = 52.0;
        let desired_speed = if dist < brake_radius {
            (cruise_speed * (dist / brake_radius).sqrt()).max(48.0)
        } else {
            cruise_speed
        };

        let ux = dx / dist;
        let uy = dy / dist;
        let target_vx = ux * desired_speed;
        let target_vy = uy * desired_speed;

        // Smooth acceleration response (~65ms time constant) so frame 1 never teleports.
        let blend = 1.0 - (-dt * 15.0).exp();
        let vx = self.velocity.0 + (target_vx - self.velocity.0) * blend;
        let vy = self.velocity.1 + (target_vy - self.velocity.1) * blend;
        let step_len = vx.hypot(vy) * dt;

        let (nx, ny, next_vel, speed, gait) = if step_len >= dist {
            (tx, ty, (0.0, 0.0), 0, None)
        } else {
            let nx = cx + vx * dt;
            let ny = cy + vy * dt;
            let spd = vx.hypot(vy);
            let gait = if spd >= 290.0 && dist > 30.0 {
                Some("running")
            } else {
                Some("walking")
            };
            (nx, ny, (vx, vy), spd.round() as u32, gait)
        };

        let moved = (nx - cx).hypot(ny - cy) >= 0.2 || (nx == tx && ny == ty);
        self.current = Some((nx, ny));
        self.velocity = next_vel;
        if gait.is_none() {
            self.leg_total_dist = 0.0;
        }
        Some(AvatarMotionFrame {
            pos: (nx, ny),
            moved,
            gait,
            facing: self.facing,
            speed,
        })
    }
}

fn default_facing_for_dock(dock: Option<DockEdge>, fallback: i8) -> i8 {
    match dock {
        Some(DockEdge::Right) => -1,
        Some(DockEdge::Left) => 1,
        _ => {
            if fallback == 0 {
                -1
            } else {
                fallback
            }
        }
    }
}

/// Snapshot sent to `bubble.html` when a bubble is shown or updated.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BubbleView {
    pub visible: bool,
    pub text: String,
    pub persona: Option<String>,
    pub ttl_ms: u64,
    pub remaining_ms: u64,
}

/// Snapshot sent to `highlight.html` when a read-only highlight is shown or cleared.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HighlightView {
    pub visible: bool,
    pub label: Option<String>,
    pub ttl_ms: u64,
}

/// Resulting window geometries and view updates after one coordinator cycle or command batch.
#[derive(Debug, Clone, PartialEq)]
pub struct CompanionStep {
    pub avatar_rect: ScreenRect,
    pub avatar_view: AvatarView,
    pub bubble_rect: Option<ScreenRect>,
    pub bubble_view: BubbleView,
    pub highlight_rect: Option<ScreenRect>,
    pub highlight_view: HighlightView,
    /// `Some(prefill)` when `RaiseChatbox` was emitted in this step.
    pub raise_chatbox: Option<Option<String>>,
    /// `true` when `DismissChatbox` was emitted in this step.
    pub dismiss_chatbox: bool,
}

#[derive(Debug, Clone)]
struct ActiveBubble {
    text: String,
    persona: Option<String>,
    ttl_ms: u64,
    expires_at_ms: u64,
    origin: BubbleOrigin,
}

#[derive(Debug, Clone)]
struct ActiveHighlightView {
    target: ScreenRect,
    label: Option<String>,
    ttl_ms: u64,
}

/// The two halves of a cross-display teleport. The window stays on the source display for
/// `Out`, moves once on the swap, and plays `In` on the destination display.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TeleportPhase {
    Out,
    In,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct ActiveTeleport {
    phase: TeleportPhase,
    started_ms: u64,
    destination: ScreenRect,
    source_display: ScreenRect,
    target_display: ScreenRect,
}

impl ActiveTeleport {
    fn display(&self) -> ScreenRect {
        match self.phase {
            TeleportPhase::Out => self.source_display,
            TeleportPhase::In => self.target_display,
        }
    }
}

/// What the companion loop should do next with an in-flight teleport.
#[derive(Debug, Clone, PartialEq)]
pub enum TeleportAction {
    None,
    /// The departure animation finished: move the avatar window to `destination`.
    Swap {
        destination: ScreenRect,
        step: CompanionStep,
    },
    /// The arrival animation finished: ordinary idle upkeep may own the pose again.
    Complete {
        step: CompanionStep,
    },
}

/// A pure decision helper for the cross-display teleport: the destination has to stay stable for
/// a moment, and consecutive teleports are rate-limited. `Hold` means the cat stays at its drawn
/// spot (showing a look toward the other display) instead of starting a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TeleportDecision {
    None,
    Hold,
    Teleport,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct PendingTeleport {
    since_ms: u64,
    target_display: ScreenRect,
    target: (f64, f64),
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct TeleportGate {
    pending: Option<PendingTeleport>,
    last_teleport_ms: Option<u64>,
}

impl TeleportGate {
    /// Feeds one locomotion target into the gate. `cross_display` and `target_display` come from
    /// the UI layer, which knows the physical monitor identity.
    pub fn update(
        &mut self,
        now_ms: u64,
        cross_display: bool,
        distance: f64,
        target_display: ScreenRect,
        target: (f64, f64),
    ) -> TeleportDecision {
        if !cross_display || distance < TELEPORT_MIN_DISTANCE {
            self.pending = None;
            return TeleportDecision::None;
        }
        let same_pending = self.pending.is_some_and(|pending| {
            same_display_rect(pending.target_display, target_display)
                && (pending.target.0 - target.0).hypot(pending.target.1 - target.1) <= 8.0
        });
        if !same_pending {
            self.pending = Some(PendingTeleport {
                since_ms: now_ms,
                target_display,
                target,
            });
        }
        let Some(pending) = self.pending else {
            return TeleportDecision::Hold;
        };
        let stable = now_ms.saturating_sub(pending.since_ms) >= TELEPORT_FOCUS_STABLE_MS;
        let cooled = self
            .last_teleport_ms
            .is_none_or(|at| now_ms.saturating_sub(at) >= TELEPORT_COOLDOWN_MS);
        if stable && cooled {
            TeleportDecision::Teleport
        } else {
            TeleportDecision::Hold
        }
    }

    /// Records that a teleport actually started, starting the cooldown.
    pub fn mark_teleported(&mut self, now_ms: u64) {
        self.last_teleport_ms = Some(now_ms);
        self.pending = None;
    }
}

fn same_display_rect(a: ScreenRect, b: ScreenRect) -> bool {
    (a.x - b.x).abs() < 1.0
        && (a.y - b.y).abs() < 1.0
        && (a.width - b.width).abs() < 1.0
        && (a.height - b.height).abs() < 1.0
}

/// Pure Rust state coordinator for the Desktop Companion UI Shell.
#[derive(Debug, Clone)]
pub struct CompanionCoordinator {
    engine: BehaviorEngine,
    arbiter: PresentationArbiter,
    working_set: AttentionWorkingSet,
    avatar_view: AvatarView,
    animation_until_ms: Option<u64>,
    idle_since_ms: u64,
    last_focused_scene: Option<String>,
    last_windows: Vec<WindowFrame>,
    highlight_anchor: Option<(String, ScreenRect, ScreenRect)>,
    bubble: Option<ActiveBubble>,
    highlight: Option<ActiveHighlightView>,
    snoozed_until_ms: Option<u64>,
    last_display: ScreenRect,
    /// The cat-anchored chatbox is open. It stays open when the user clicks elsewhere; only the
    /// input focus and recent input decide whether the user is still attending to it.
    chatbox_open: bool,
    /// The user is interacting with the open chatbox (focus or pointer over it). Only then does
    /// the cat settle and face it; once attention leaves the input, the cat resumes its
    /// working-set-driven movement.
    chatbox_attended: bool,
    /// The last panel input, click or scroll, held for a short grace so a keystroke or a wheel
    /// notch keeps the cat settled even if the OS focus report lags behind.
    chatbox_input_until_ms: Option<u64>,
    chatbox_side: Option<ChatboxSide>,
    /// Animation that reflects the conversation (e.g. `typing` while the answer is pending).
    chat_activity: Option<String>,
    /// What the next displayed bubble says. Each submission sets it before the arbiter applies
    /// its commands, so Expand can tell a proactive remark from an answer summary (F3).
    pending_bubble_origin: BubbleOrigin,
    /// A cross-display teleport in progress. While it runs, locomotion is frozen and the pose is
    /// owned by the departure/arrival animation.
    teleport: Option<ActiveTeleport>,
    /// The origin of a bubble that timed out on its TTL since the caller last asked. The gate
    /// counts an expiry as ignored, like a dismissal; `take_expired_bubble` hands it over once.
    expired_bubble: Option<BubbleOrigin>,
}

impl CompanionCoordinator {
    pub fn new() -> Self {
        let default_display = ScreenRect {
            x: 0.0,
            y: 0.0,
            width: 1440.0,
            height: 900.0,
        };
        let initial_origin = (
            default_display.x + default_display.width - AVATAR_SIZE.0 - 24.0,
            default_display.y + default_display.height - AVATAR_SIZE.1 - 48.0,
        );
        Self {
            engine: BehaviorEngine::new(initial_origin, AVATAR_SIZE, DebounceRules::default()),
            arbiter: PresentationArbiter::new(PersonaRules::default()),
            working_set: AttentionWorkingSet::default(),
            avatar_view: AvatarView::default(),
            animation_until_ms: None,
            idle_since_ms: 0,
            last_focused_scene: None,
            last_windows: Vec::new(),
            highlight_anchor: None,
            bubble: None,
            highlight: None,
            snoozed_until_ms: None,
            last_display: default_display,
            chatbox_open: false,
            chatbox_attended: false,
            chatbox_input_until_ms: None,
            chatbox_side: None,
            chat_activity: None,
            pending_bubble_origin: BubbleOrigin::Proactive,
            teleport: None,
            expired_bubble: None,
        }
    }

    /// Applies the `[debounce]` and `[persona]` rules from Settings, at startup and on every
    /// save or reload, so the coordinator never runs on a stale copy.
    pub fn set_rules(&mut self, debounce: &DebounceRules, persona: &PersonaRules) {
        self.engine.set_debounce(debounce.clone());
        self.arbiter.set_persona_rules(persona.clone());
    }

    pub fn is_chatbox_open(&self) -> bool {
        self.chatbox_open
    }

    pub fn is_chatbox_attended(&self, now_ms: u64) -> bool {
        self.chatbox_open
            && (self.chatbox_attended
                || self
                    .chatbox_input_until_ms
                    .is_some_and(|until| now_ms < until))
    }

    /// Wakes a napping cat and puts its last position back inside `display` if needed.
    pub fn wake(&mut self, display: ScreenRect, now_ms: u64) {
        self.cancel_teleport();
        self.ensure_on_screen(display);
        self.wake_energy();
        self.idle_since_ms = now_ms;
    }

    fn wake_energy(&mut self) {
        self.snoozed_until_ms = None;
        self.avatar_view.snoozed = false;
        self.animation_until_ms = None;
        self.avatar_view.speed = 0;
        if matches!(
            self.avatar_view.animation.as_str(),
            "napping" | "grooming" | "idle"
        ) {
            self.avatar_view.animation = "curious".into();
        }
    }

    fn ensure_on_screen(&mut self, display: ScreenRect) {
        let rect = self.engine.avatar();
        let inside = rect.x >= display.x
            && rect.y >= display.y
            && rect.x + rect.width <= display.x + display.width
            && rect.y + rect.height <= display.y + display.height;
        if !inside {
            self.engine.place_at(ScreenRect {
                x: (display.x + display.width - rect.width - 24.0).max(display.x),
                y: (display.y + display.height - rect.height - 48.0).max(display.y),
                width: rect.width,
                height: rect.height,
            });
        }
    }

    /// Opens or closes the cat-anchored chatbox. Opening counts as attendance: the panel takes
    /// focus, so the cat settles and faces it. Closing ends the conversation animation.
    pub fn set_chatbox(&mut self, side: Option<ChatboxSide>) {
        self.chatbox_open = side.is_some();
        self.chatbox_side = side;
        if self.chatbox_open {
            self.cancel_teleport();
            self.chatbox_attended = true;
        } else {
            self.chatbox_attended = false;
            self.chatbox_input_until_ms = None;
            self.clear_chat_activity();
        }
    }

    /// Updates the side the attended cat faces when the open card flips to another side. This is
    /// deliberately separate from [`Self::set_chatbox`]: a flip must not re-attend a panel the user
    /// has already left, which would freeze an unattended cat.
    pub fn set_chatbox_side(&mut self, side: ChatboxSide) {
        if self.chatbox_open {
            self.chatbox_side = Some(side);
        }
    }

    /// Whether focus or the pointer is on the open chatbox. The panel stays open either way;
    /// this only decides whether the cat is settled and facing it.
    pub fn set_chatbox_attended(&mut self, attended: bool) {
        if self.chatbox_open {
            self.chatbox_attended = attended;
        }
    }

    /// A panel input, click or scroll: the user is still attending to the conversation.
    pub fn note_chatbox_input(&mut self, now_ms: u64) {
        if self.chatbox_open {
            self.chatbox_input_until_ms = Some(now_ms.saturating_add(CHATBOX_INPUT_GRACE_MS));
        }
    }

    /// Sets the cat's conversation state animation (`typing` while waiting, etc.).
    pub fn set_chat_activity(&mut self, activity: Option<&str>) {
        if !self.chatbox_open {
            return;
        }
        match activity {
            Some(activity) => self.chat_activity = Some(activity.to_string()),
            None => self.clear_chat_activity(),
        }
    }

    /// Ends the conversation's animation without disturbing a transient reaction (`nod`) that is
    /// still running. Ordinary idle upkeep resumes on the next tick.
    /// Whether the current animation is the conversation pose rather than a click/scroll reaction.
    /// Both reuse `typing`/`nod`, but only the conversation pose is untimed.
    fn is_conversation_pose(&self) -> bool {
        self.animation_until_ms.is_none()
            && self
                .chat_activity
                .as_deref()
                .is_some_and(|activity| activity == self.avatar_view.animation)
    }

    fn clear_chat_activity(&mut self) {
        if let Some(activity) = self.chat_activity.take()
            && self.animation_until_ms.is_none()
            && self.avatar_view.animation == activity
        {
            self.avatar_view.animation = "idle".into();
        }
    }

    /// The avatar's current logical rect, used to anchor the companion chatbox.
    pub fn avatar_rect(&self) -> ScreenRect {
        self.engine.avatar()
    }

    /// Moves the engine's avatar to `rect` and drops its cached dock/emission targets, so the
    /// frozen chatbox tick uses the position the user can actually see.
    pub fn place_avatar_at(&mut self, rect: ScreenRect) {
        self.cancel_teleport();
        self.engine.place_at(rect);
    }

    /// Whether a cross-display teleport owns the pose right now.
    pub fn is_teleporting(&self) -> bool {
        self.teleport.is_some()
    }

    /// Starts the two-phase teleport at the drawn spot. The caller is responsible for stopping
    /// the motion controller at `source`; this method freezes the engine and emits `teleport-out`.
    /// `facing_hint` is the physical left/right direction of the destination (`0` when unknown or
    /// vertically stacked); monitor logical rects use per-display scales and can overlap, so the
    /// logical x difference alone need not point at the other display.
    pub fn begin_teleport(
        &mut self,
        now_ms: u64,
        source: ScreenRect,
        destination: ScreenRect,
        source_display: ScreenRect,
        target_display: ScreenRect,
        facing_hint: i8,
    ) -> CompanionStep {
        self.engine.place_at(source);
        self.last_display = source_display;
        self.idle_since_ms = now_ms;
        self.animation_until_ms = None;
        self.avatar_view.speed = 0;
        if facing_hint != 0 {
            self.avatar_view.facing = facing_hint;
        } else {
            let dx = destination.x - source.x;
            if dx.abs() > 2.0 {
                self.avatar_view.facing = if dx < 0.0 { -1 } else { 1 };
            }
        }
        self.avatar_view.animation = "teleport-out".into();
        self.teleport = Some(ActiveTeleport {
            phase: TeleportPhase::Out,
            started_ms: now_ms,
            destination,
            source_display,
            target_display,
        });
        self.teleport_step(now_ms)
    }

    /// Holds the cat at `source` while the destination settles or the cooldown expires. The cat
    /// looks toward the other display instead of starting a run that would have to be interrupted.
    pub fn hold_for_teleport(
        &mut self,
        now_ms: u64,
        source: ScreenRect,
        source_display: ScreenRect,
        facing_hint: i8,
    ) -> CompanionStep {
        self.engine.place_at(source);
        self.last_display = source_display;
        self.avatar_view.speed = 0;
        if facing_hint != 0 {
            self.avatar_view.facing = facing_hint;
        }
        if matches!(
            self.avatar_view.animation.as_str(),
            "idle" | "grooming" | "napping" | "walking" | "running" | "moving"
        ) {
            self.idle_since_ms = now_ms;
            self.avatar_view.animation = "curious".into();
            self.animation_until_ms = Some(now_ms.saturating_add(TELEPORT_LOOK_MS));
        }
        self.teleport_step(now_ms)
    }

    /// Advances the teleport state machine. The caller moves the avatar window on `Swap`.
    pub fn poll_teleport(&mut self, now_ms: u64) -> TeleportAction {
        let Some(active) = self.teleport else {
            return TeleportAction::None;
        };
        match active.phase {
            TeleportPhase::Out if now_ms.saturating_sub(active.started_ms) >= TELEPORT_OUT_MS => {
                if let Some(active) = self.teleport.as_mut() {
                    active.phase = TeleportPhase::In;
                    active.started_ms = now_ms;
                }
                self.engine.place_at(active.destination);
                self.last_display = active.target_display;
                self.avatar_view.speed = 0;
                self.avatar_view.animation = "teleport-in".into();
                TeleportAction::Swap {
                    destination: active.destination,
                    step: self.teleport_step(now_ms),
                }
            }
            TeleportPhase::In if now_ms.saturating_sub(active.started_ms) >= TELEPORT_IN_MS => {
                self.teleport = None;
                self.idle_since_ms = now_ms;
                self.animation_until_ms = Some(now_ms.saturating_add(TELEPORT_RECOVERY_MS));
                self.avatar_view.speed = 0;
                self.avatar_view.animation = "curious".into();
                TeleportAction::Complete {
                    step: self.teleport_step(now_ms),
                }
            }
            _ => TeleportAction::None,
        }
    }

    /// Stops a teleport in progress, e.g. when the user opens the chatbox mid-flight.
    pub fn cancel_teleport(&mut self) {
        if self.teleport.take().is_some() && self.avatar_view.animation.starts_with("teleport-") {
            self.avatar_view.animation = "idle".into();
            self.animation_until_ms = None;
            self.avatar_view.speed = 0;
        }
    }

    fn teleport_step(&self, now_ms: u64) -> CompanionStep {
        let mut step = self.snapshot(now_ms, None, false);
        step.avatar_rect = self.engine.avatar();
        step.avatar_view = self.avatar_view.clone();
        step
    }

    /// A short happy reaction when the user opens the chatbox by clicking the cat.
    pub fn react_to_open(&mut self, now_ms: u64) {
        self.idle_since_ms = now_ms;
        self.avatar_view.animation = "nod".into();
        self.animation_until_ms = Some(now_ms.saturating_add(INTERACTION_PULSE_MS));
    }

    pub fn active_scene(&self) -> String {
        self.last_focused_scene
            .clone()
            .unwrap_or_else(|| "companion".into())
    }

    pub fn set_display(&mut self, display: ScreenRect) {
        if display.width > 0.0 && display.height > 0.0 {
            self.last_display = display;
        }
    }

    /// The last work area the companion ticked against, used when no monitor can be queried.
    pub fn display(&self) -> ScreenRect {
        self.last_display
    }

    pub fn dismiss_chatbox(&mut self) {
        let _ = self.arbiter.dismiss_chatbox();
    }

    /// Clears transient bubble and highlight overlays (e.g., when raising the Ask panel).
    pub fn dismiss_transient(&mut self) {
        self.bubble = None;
        self.highlight = None;
        self.highlight_anchor = None;
    }

    pub fn is_snoozed(&self, now_ms: u64) -> bool {
        self.snoozed_until_ms.is_some_and(|until| now_ms < until)
    }

    pub fn avatar_view(&self) -> AvatarView {
        self.avatar_view.clone()
    }

    /// Synchronizes live 60fps locomotion telemetry (`gait`, `facing`, `speed`) from
    /// [`AvatarMotionController`] into `avatar_view`.
    pub fn sync_live_motion(
        &mut self,
        now_ms: u64,
        gait: Option<&str>,
        facing: i8,
        speed: u32,
    ) -> AvatarView {
        // A teleport owns the pose completely; a settled motion frame must not replace the
        // departure/arrival animation or its zero speed.
        if self.teleport.is_some() {
            self.avatar_view.speed = 0;
            return self.avatar_view.clone();
        }
        // The attended-chatbox tick owns the pose: the cat faces the card and shows the
        // conversation animation. A settling motion frame must not overwrite either with a stale
        // walk facing.
        if self.is_chatbox_attended(now_ms) {
            self.avatar_view.speed = 0;
            return self.avatar_view.clone();
        }
        self.avatar_view.facing = facing;
        self.avatar_view.speed = speed;
        // A conversation pose belongs to an attended chatbox. Once attention left, locomotion
        // owns the pose: walking with `typing` would slide the cat across the screen mid-paw-tap.
        // The click/scroll reactions share those animation names but are time-boxed by
        // `animation_until_ms`, so they keep their pulse.
        let conversation_pose = self.is_conversation_pose();
        match gait {
            Some(g) => {
                self.idle_since_ms = now_ms;
                if conversation_pose
                    || matches!(
                        self.avatar_view.animation.as_str(),
                        "idle" | "grooming" | "napping" | "walking" | "running" | "moving"
                    )
                {
                    self.animation_until_ms = None;
                    self.avatar_view.animation = g.into();
                }
            }
            None => {
                if conversation_pose
                    || matches!(
                        self.avatar_view.animation.as_str(),
                        "walking" | "running" | "moving"
                    )
                {
                    self.animation_until_ms = None;
                    self.idle_since_ms = now_ms;
                    self.avatar_view.animation = self.resting_animation(now_ms).into();
                }
            }
        }
        self.avatar_view.clone()
    }

    fn resting_animation(&self, now_ms: u64) -> &'static str {
        if self.is_snoozed(now_ms) {
            return "napping";
        }
        let idle_elapsed = now_ms.saturating_sub(self.idle_since_ms);
        if idle_elapsed >= NAP_IDLE_AFTER_MS {
            "napping"
        } else {
            let phase = idle_elapsed % GROOM_CYCLE_PERIOD_MS;
            if (GROOM_CYCLE_START_MS..GROOM_CYCLE_START_MS + GROOM_DURATION_MS).contains(&phase) {
                "grooming"
            } else {
                "idle"
            }
        }
    }

    /// The bubble on screen, by origin, whether or not it has expired: the caller records the
    /// user's action against the proactive gate only for a remark the gate itself released.
    pub fn bubble_origin(&self) -> Option<BubbleOrigin> {
        self.bubble.as_ref().map(|bubble| bubble.origin)
    }

    /// Takes the origin of a bubble that expired on its TTL since the last call. The proactive
    /// gate counts an expiry as ignored, like a dismissal; an answer bubble is not reported.
    pub fn take_expired_bubble(&mut self) -> Option<BubbleOrigin> {
        self.expired_bubble.take()
    }

    /// Takes a proactive bubble that is still on screen, returning its text. The attention epoch
    /// changed, so the remark is about a window the user has left: it must not stay visible over
    /// the new one, and the caller may keep the text in the tray instead. An answer bubble is
    /// left alone; it belongs to the open conversation. A bubble already past its TTL is left in
    /// place: the tick reports it as an expiry (an ignore), and an expired remark must not be
    /// offered again as a live draft.
    pub fn take_proactive_bubble(&mut self, now_ms: u64) -> Option<String> {
        let bubble = self.bubble.as_ref()?;
        if bubble.origin != BubbleOrigin::Proactive || now_ms >= bubble.expires_at_ms {
            return None;
        }
        self.bubble.take().map(|bubble| bubble.text)
    }

    /// Drops a proactive bubble without handing its text on. A capture-policy change ends the
    /// workspace it was about: the text must not outlive the revocation, not even in the tray.
    /// An answer bubble is left alone; it belongs to the open conversation.
    pub fn drop_proactive_bubble(&mut self) {
        if self
            .bubble
            .as_ref()
            .is_some_and(|bubble| bubble.origin == BubbleOrigin::Proactive)
        {
            self.bubble = None;
        }
    }

    /// Removes the current bubble when it is exactly this origin and text. A caller whose bubble
    /// surface could not be shown uses this: the coordinator would otherwise keep showing it on
    /// later ticks (after the look settled silent) and expire it as an ignore the user never
    /// caused. A different bubble is left untouched. Returns whether one was removed.
    pub fn discard_bubble(&mut self, origin: BubbleOrigin, text: &str) -> bool {
        let matched = self
            .bubble
            .as_ref()
            .is_some_and(|bubble| bubble.origin == origin && bubble.text == text);
        if matched {
            self.bubble = None;
        }
        matched
    }

    pub fn bubble_view(&self, now_ms: u64) -> BubbleView {
        match &self.bubble {
            Some(b) if now_ms < b.expires_at_ms => BubbleView {
                visible: true,
                text: b.text.clone(),
                persona: b.persona.clone(),
                ttl_ms: b.ttl_ms,
                remaining_ms: b.expires_at_ms.saturating_sub(now_ms),
            },
            _ => BubbleView::default(),
        }
    }

    pub fn highlight_view(&self) -> HighlightView {
        match &self.highlight {
            Some(h) => HighlightView {
                visible: true,
                label: h.label.clone(),
                ttl_ms: h.ttl_ms,
            },
            None => HighlightView::default(),
        }
    }

    /// The attention epoch: advances on every foreground focus change, so a proactive look from
    /// an older epoch can be recognized as describing a window the user has left.
    pub fn attention_epoch(&self) -> u64 {
        self.working_set.epoch()
    }

    /// When the current focus episode began, in the coordinator's monotonic clock.
    pub fn attention_focus_since_ms(&self) -> Option<u64> {
        self.working_set.focus_since_ms()
    }

    /// Records a user input interaction (`Focus`, `Click`, `HoverScroll`, `CursorDwell`) for
    /// multi-window working-set scoring and triggers a subtle companion reaction on active input.
    pub fn record_interaction(&mut self, now_ms: u64, app: &str, kind: InteractionKind) {
        self.working_set.record_event(now_ms, app, kind);
        if !self.is_chatbox_attended(now_ms)
            && matches!(
                self.avatar_view.animation.as_str(),
                "idle" | "grooming" | "napping"
            )
            && matches!(kind, InteractionKind::Click | InteractionKind::HoverScroll)
        {
            self.idle_since_ms = now_ms;
            self.avatar_view.animation = match kind {
                InteractionKind::Click => "nod".into(),
                _ => "typing".into(),
            };
            self.animation_until_ms = Some(now_ms.saturating_add(INTERACTION_PULSE_MS));
        }
    }

    /// Runs one mechanical and presentation upkeep cycle at `now_ms`.
    pub fn tick(
        &mut self,
        now_ms: u64,
        display: ScreenRect,
        cursor: (f64, f64),
        z_windows: &[WindowFrame],
        focused_app: Option<&str>,
        tracked_highlight: Option<ScreenRect>,
    ) -> CompanionStep {
        self.last_display = display;
        // A teleport owns the pose and the position until its arrival animation completes. The
        // working set and arbiter can wait a few hundred milliseconds; locomotion must not fight
        // the departure/arrival frames.
        if let Some(active) = self.teleport {
            self.last_display = active.display();
            let mut step = self.snapshot(now_ms, None, false);
            step.avatar_rect = self.engine.avatar();
            step.avatar_view = self.avatar_view.clone();
            return step;
        }
        if self.idle_since_ms == 0 {
            self.idle_since_ms = now_ms;
        }
        let prev_avatar = self.engine.avatar();

        // Expire snooze and transient animation states.
        if self.snoozed_until_ms.is_some_and(|until| now_ms >= until) {
            self.snoozed_until_ms = None;
        }
        self.avatar_view.snoozed = self.is_snoozed(now_ms);
        if self.animation_until_ms.is_some_and(|until| now_ms >= until) {
            self.animation_until_ms = None;
            self.idle_since_ms = now_ms;
            self.avatar_view.speed = 0;
            self.avatar_view.animation = self.resting_animation(now_ms).into();
        }
        // Expire bubble on TTL. Leaving one to expire is an ignoring outcome for the gate, so
        // the loop can record it exactly once; a dismissal already recorded its own.
        if let Some(bubble) = self.bubble.as_ref().filter(|b| now_ms >= b.expires_at_ms) {
            self.expired_bubble = Some(bubble.origin);
            self.bubble = None;
        }

        // An attended chatbox freezes locomotion: the user's attention is on the input, so the cat
        // settles and faces the card instead of dodging the cursor or re-docking. Once focus moves
        // elsewhere the panel stays open but the cat resumes its working-set-driven movement.
        // TTLs still expire through the arbiter.
        if self.is_chatbox_attended(now_ms) {
            self.last_windows = z_windows.to_vec();
            self.idle_since_ms = now_ms;
            self.avatar_view.speed = 0;
            if let Some(side) = self.chatbox_side {
                match side {
                    ChatboxSide::Left => self.avatar_view.facing = -1,
                    ChatboxSide::Right => self.avatar_view.facing = 1,
                    ChatboxSide::Above | ChatboxSide::Below => {}
                }
            }
            if self.animation_until_ms.is_none() {
                self.avatar_view.animation =
                    self.chat_activity.clone().unwrap_or_else(|| "idle".into());
            }
            let prev_avatar = self.engine.avatar();
            let cmds = self.arbiter.tick(now_ms, tracked_highlight).commands;
            let mut step = self.apply_commands_from(now_ms, prev_avatar, cmds);
            // `display` is the focused window's monitor here, which may be another screen; the
            // snapshot clamps the cat against it. The settled cat must stay on the display it was
            // placed on, or the clamp would glide it (and its open chatbox) across monitors.
            step.avatar_rect = self.engine.avatar();
            return CompanionStep {
                avatar_view: self.avatar_view.clone(),
                ..step
            };
        }

        // The conversation animation is attended-only. A stationary cat must not keep `typing`
        // forever after the user clicks another app; `chat_activity` stays so returning attention
        // restores it, but locomotion/idle owns the pose while attention is elsewhere. A timed
        // click/scroll reaction (`typing`/`nod`) is left to expire on its own.
        if self.is_conversation_pose() {
            self.avatar_view.animation = "idle".into();
        }

        // Resolve the focused window and effective focused app ID first so AttentionWorkingSet
        // and GeometrySnapshot always agree on which window holds focus.
        let focused_window = z_windows
            .iter()
            .find(|w| {
                focused_app
                    .filter(|s| !s.is_empty())
                    .is_some_and(|f| f == w.app)
            })
            .or_else(|| z_windows.first())
            .cloned();
        let effective_focused = focused_window
            .as_ref()
            .map(|w| w.app.clone())
            .or_else(|| focused_app.filter(|s| !s.is_empty()).map(String::from));

        // 1. Update multi-window AttentionWorkingSet.
        let active = self.working_set.update(
            now_ms,
            z_windows,
            effective_focused.as_deref(),
            Some(cursor),
        );
        let ws_scenes: Vec<String> = active
            .iter()
            .filter(|w| !w.app.is_empty())
            .map(|w| w.app.clone())
            .collect();
        let ping_pong = self.working_set.is_ping_pong_active(now_ms);
        self.arbiter.set_working_set_scenes(ws_scenes);
        self.arbiter.set_cognitive_flow(ping_pong);

        // 2. Notify arbiter if the focused scene changed (retaining highlights on co-present
        //    working-set windows automatically) and trigger a brief "curious" glance animation.
        let mut cmds = Vec::new();
        if let Some(scene) = effective_focused.as_deref().filter(|s| !s.is_empty()) {
            let scene_switched = self
                .last_focused_scene
                .as_deref()
                .is_some_and(|prev| prev != scene);
            self.last_focused_scene = Some(scene.to_string());
            cmds.extend(self.arbiter.scene_changed(scene).commands);
            if scene_switched
                && !ping_pong
                && matches!(
                    self.avatar_view.animation.as_str(),
                    "idle" | "grooming" | "napping"
                )
            {
                self.idle_since_ms = now_ms;
                self.avatar_view.animation = "curious".into();
                self.animation_until_ms = Some(now_ms.saturating_add(FOCUS_GLANCE_MS));
            }
        }

        // 3. Build GeometrySnapshot with focused window and co-planar working-set obstacles.
        self.last_windows = z_windows.to_vec();
        let resolved_tracked = tracked_highlight.or_else(|| {
            let (scene, orig_win, orig_target) = self.highlight_anchor.as_ref()?;
            let w = z_windows.iter().find(|w| w.app == *scene)?;
            Some(ScreenRect {
                x: orig_target.x + (w.rect.x - orig_win.x),
                y: orig_target.y + (w.rect.y - orig_win.y),
                width: orig_target.width,
                height: orig_target.height,
            })
        });
        let geo = GeometrySnapshot {
            cursor,
            display,
            focused_window,
            text_bodies: Vec::new(),
            carets: Vec::new(),
            working_set_windows: self.working_set.secondary_window_rects(),
            ping_pong_active: ping_pong,
        };

        // 4. Run BehaviorEngine and PresentationArbiter upkeep.
        cmds.extend(self.engine.tick(now_ms, &geo));
        cmds.extend(self.arbiter.tick(now_ms, resolved_tracked).commands);

        let step = self.apply_commands_from(now_ms, prev_avatar, cmds);
        // When no transient animation is active, let the cat naturally transition between sitting,
        // cleaning its fur ("grooming"), and napping ("napping").
        if self.animation_until_ms.is_none()
            && matches!(
                self.avatar_view.animation.as_str(),
                "idle" | "grooming" | "napping"
            )
        {
            self.avatar_view.animation = self.resting_animation(now_ms).into();
            return CompanionStep {
                avatar_view: self.avatar_view.clone(),
                ..step
            };
        }
        step
    }

    /// Submits an [`AnalysisResult`] through [`PresentationArbiter`] and applies the resulting
    /// commands. While snoozed, non-escalated `Bubble` results downgrade to `Animation`.
    pub fn submit_analysis(
        &mut self,
        now_ms: u64,
        result: AnalysisResult,
        escalation: Option<OutputGrade>,
    ) -> CompanionStep {
        self.submit_analysis_as(now_ms, result, escalation, BubbleOrigin::Proactive)
    }

    /// [`Self::submit_analysis`] with the bubble's origin recorded, so Expand knows whether the
    /// text may seed a new conversation or belongs to the one already open (F3).
    pub fn submit_analysis_as(
        &mut self,
        now_ms: u64,
        mut result: AnalysisResult,
        escalation: Option<OutputGrade>,
        origin: BubbleOrigin,
    ) -> CompanionStep {
        if self.is_snoozed(now_ms) && escalation.is_none() && result.grade == OutputGrade::Bubble {
            result.grade = OutputGrade::Animation;
        }
        if self.last_focused_scene.is_none() || escalation == Some(OutputGrade::RaisedChatbox) {
            self.last_focused_scene = Some(result.scene.clone());
            let _ = self.arbiter.scene_changed(&result.scene);
        }
        let submitted_scene = result.scene.clone();
        let submitted_hl = result.highlight.as_ref().map(|h| h.target);
        let prev_avatar = self.engine.avatar();
        self.pending_bubble_origin = origin;
        let out = self.arbiter.submit(now_ms, result, escalation);
        if out
            .commands
            .iter()
            .any(|c| matches!(c, PresentationCommand::ShowHighlight(_)))
            && let Some(target) = submitted_hl
        {
            self.highlight_anchor = self
                .last_windows
                .iter()
                .find(|w| w.app == submitted_scene)
                .map(|w| (submitted_scene, w.rect, target));
        }
        self.apply_commands_from(now_ms, prev_avatar, out.commands)
    }

    /// Handles a user action on the `bubble` window (`Dismiss`, `Snooze`, `Expand`).
    /// Returns the bubble's text and origin when `Expand` is chosen, so the caller knows whether
    /// it may seed a new conversation (a proactive remark) or must reopen the answer's own one.
    pub fn handle_bubble_action(
        &mut self,
        now_ms: u64,
        action: BubbleAction,
    ) -> Option<(String, BubbleOrigin)> {
        let taken = self.bubble.take();
        match action {
            BubbleAction::Dismiss => {
                self.highlight = None;
                self.highlight_anchor = None;
                None
            }
            BubbleAction::Snooze => {
                self.snoozed_until_ms = Some(now_ms.saturating_add(SNOOZE_DURATION_MS));
                self.avatar_view.snoozed = true;
                // A teleport owns the pose until its arrival completes; replacing the departure
                // or arrival here would make the swap visible.
                if self.teleport.is_none() && self.animation_until_ms.is_none() {
                    self.avatar_view.animation = "napping".into();
                }
                self.highlight = None;
                self.highlight_anchor = None;
                None
            }
            BubbleAction::Expand => {
                self.highlight = None;
                self.highlight_anchor = None;
                taken.map(|b| (b.text, b.origin))
            }
        }
    }

    fn apply_commands_from(
        &mut self,
        now_ms: u64,
        prev_avatar: ScreenRect,
        commands: Vec<PresentationCommand>,
    ) -> CompanionStep {
        let mut raise_chatbox = None;
        let mut dismiss_chatbox = false;
        for cmd in commands {
            match cmd {
                PresentationCommand::AvatarMove(m) => {
                    self.avatar_view.dock = m.dock;
                    self.idle_since_ms = now_ms;
                    let dx = m.to.x - prev_avatar.x;
                    let dy = m.to.y - prev_avatar.y;
                    let dist = dx.hypot(dy);
                    if dx.abs() > 2.0 {
                        self.avatar_view.facing = if dx < 0.0 { -1 } else { 1 };
                    } else {
                        self.avatar_view.facing =
                            default_facing_for_dock(m.dock, self.avatar_view.facing);
                    }
                    // The departure/arrival animation owns the pose while a teleport runs; the
                    // engine's target is already on the destination display, but the cat is not
                    // walking there.
                    if self.teleport.is_none() {
                        let gait = if dist >= RUN_DISTANCE_THRESHOLD {
                            "running"
                        } else {
                            "walking"
                        };
                        self.avatar_view.speed = if dist >= RUN_DISTANCE_THRESHOLD {
                            480
                        } else {
                            220
                        };
                        // Do not overwrite an explicit higher-priority expression with locomotion,
                        // but an unattended conversation pose is not one: the cat may have started
                        // walking while `typing` was still showing. Timed click/scroll reactions
                        // keep their pulse.
                        let conversation_pose =
                            !self.is_chatbox_attended(now_ms) && self.is_conversation_pose();
                        if conversation_pose
                            || matches!(
                                self.avatar_view.animation.as_str(),
                                "idle" | "grooming" | "napping" | "walking" | "running" | "moving"
                            )
                        {
                            self.avatar_view.animation = gait.into();
                            self.animation_until_ms =
                                Some(now_ms.saturating_add(MOVE_ANIMATION_MS));
                        }
                    }
                }
                PresentationCommand::AvatarAnimate(a) => {
                    if self.teleport.is_none() {
                        self.idle_since_ms = now_ms;
                        self.avatar_view.animation = normalize_animation_name(&a.animation);
                        self.animation_until_ms =
                            Some(now_ms.saturating_add(a.duration_ms.max(300)));
                    }
                }
                PresentationCommand::ShowBubble(b) => {
                    if !self.is_snoozed(now_ms) {
                        let ttl_ms = b.ttl_ms.max(1_000);
                        self.bubble = Some(ActiveBubble {
                            text: b.text,
                            persona: b.persona,
                            ttl_ms,
                            expires_at_ms: now_ms.saturating_add(ttl_ms),
                            origin: self.pending_bubble_origin,
                        });
                    }
                }
                PresentationCommand::ShowHighlight(h) => {
                    self.highlight = Some(ActiveHighlightView {
                        target: h.target,
                        label: h.label,
                        ttl_ms: h.ttl_ms,
                    });
                }
                PresentationCommand::ClearHighlight => {
                    self.highlight = None;
                    self.highlight_anchor = None;
                }
                PresentationCommand::RaiseChatbox(r) => {
                    self.bubble = None;
                    self.highlight = None;
                    self.highlight_anchor = None;
                    raise_chatbox = Some(r.question);
                }
                PresentationCommand::DismissChatbox => {
                    dismiss_chatbox = true;
                }
            }
        }
        self.snapshot(now_ms, raise_chatbox, dismiss_chatbox)
    }

    fn snapshot(
        &self,
        now_ms: u64,
        raise_chatbox: Option<Option<String>>,
        dismiss_chatbox: bool,
    ) -> CompanionStep {
        let avatar_rect = clamp_rect_to_display(self.engine.avatar(), self.last_display);
        let obstacles = self.working_set.secondary_window_rects();
        let bubble_view = self.bubble_view(now_ms);
        let bubble_rect = bubble_view.visible.then(|| {
            place_bubble_near_avatar(
                avatar_rect,
                BUBBLE_SIZE,
                self.avatar_view.dock,
                self.last_display,
                &obstacles,
            )
        });
        let highlight_view = self.highlight_view();
        let highlight_rect = self
            .highlight
            .as_ref()
            .map(|h| highlight_window_rect(h.target, h.label.is_some(), self.last_display));
        CompanionStep {
            avatar_rect,
            avatar_view: self.avatar_view.clone(),
            bubble_rect,
            bubble_view,
            highlight_rect,
            highlight_view,
            raise_chatbox,
            dismiss_chatbox,
        }
    }
}

fn normalize_animation_name(raw: &str) -> String {
    match raw.trim().to_lowercase().as_str() {
        "running" | "run" | "sprint" => "running",
        "walking" | "walk" | "moving" | "move" => "walking",
        "grooming" | "groom" | "clean" => "grooming",
        "napping" | "nap" | "sleep" | "sleeping" => "napping",
        "typing" | "type" => "typing",
        "curious" | "glance" | "look" => "curious",
        "alert" | "warn" | "surprise" => "alert",
        "nod" | "agree" => "nod",
        _ => "curious",
    }
    .into()
}

/// Converts a normalized `0.0..=1.0` [`driver::Rect`] on `display` into a logical [`ScreenRect`].
pub fn normalize_to_screen_rect(norm: Rect, display: ScreenRect) -> ScreenRect {
    ScreenRect {
        x: display.x + norm.x.clamp(0.0, 1.0) * display.width,
        y: display.y + norm.y.clamp(0.0, 1.0) * display.height,
        width: (norm.width.clamp(0.0, 1.0) * display.width).max(0.0),
        height: (norm.height.clamp(0.0, 1.0) * display.height).max(0.0),
    }
}

/// Converts a logical [`ScreenRect`]'s origin into physical pixel coordinates `(x, y)` for Tauri.
#[allow(dead_code)]
pub fn logical_to_physical_pos(rect: ScreenRect, scale: f64) -> (i32, i32) {
    let s = if scale > 0.0 { scale } else { 1.0 };
    ((rect.x * s).round() as i32, (rect.y * s).round() as i32)
}

/// Converts a logical [`ScreenRect`]'s size into physical pixel dimensions `(width, height)`.
#[allow(dead_code)]
pub fn logical_to_physical_size(rect: ScreenRect, scale: f64) -> (u32, u32) {
    let s = if scale > 0.0 { scale } else { 1.0 };
    (
        (rect.width * s).round().max(1.0) as u32,
        (rect.height * s).round().max(1.0) as u32,
    )
}

/// Clamps `rect` so it stays completely inside `display`.
pub fn clamp_rect_to_display(rect: ScreenRect, display: ScreenRect) -> ScreenRect {
    let max_x = (display.x + display.width - rect.width).max(display.x);
    let max_y = (display.y + display.height - rect.height).max(display.y);
    ScreenRect {
        x: rect.x.clamp(display.x, max_x),
        y: rect.y.clamp(display.y, max_y),
        width: rect.width.min(display.width),
        height: rect.height.min(display.height),
    }
}

/// Computes the bounded window rect for the read-only `highlight` overlay around `target`,
/// clamped to `display`.
pub fn highlight_window_rect(
    target: ScreenRect,
    has_label: bool,
    display: ScreenRect,
) -> ScreenRect {
    let label_pad = if has_label {
        HIGHLIGHT_LABEL_HEIGHT
    } else {
        0.0
    };
    let expanded = ScreenRect {
        x: target.x - HIGHLIGHT_MARGIN,
        y: target.y - HIGHLIGHT_MARGIN - label_pad,
        width: target.width + HIGHLIGHT_MARGIN * 2.0,
        height: target.height + HIGHLIGHT_MARGIN * 2.0 + label_pad,
    };
    clamp_rect_to_display(expanded, display)
}

/// Places the `bubble` window on one of the 4 sides around `avatar`, preferring the side that
/// stays inside `display` without overlapping `avatar` or `obstacles`.
pub fn place_bubble_near_avatar(
    avatar: ScreenRect,
    bubble_size: (f64, f64),
    dock: Option<DockEdge>,
    display: ScreenRect,
    obstacles: &[ScreenRect],
) -> ScreenRect {
    let (bw, bh) = bubble_size;
    let acx = avatar.x + avatar.width * 0.5;
    let acy = avatar.y + avatar.height * 0.5;

    let left = ScreenRect {
        x: avatar.x - BUBBLE_GAP - bw,
        y: acy - bh * 0.5,
        width: bw,
        height: bh,
    };
    let right = ScreenRect {
        x: avatar.x + avatar.width + BUBBLE_GAP,
        y: acy - bh * 0.5,
        width: bw,
        height: bh,
    };
    let top = ScreenRect {
        x: acx - bw * 0.5,
        y: avatar.y - BUBBLE_GAP - bh,
        width: bw,
        height: bh,
    };
    let bottom = ScreenRect {
        x: acx - bw * 0.5,
        y: avatar.y + avatar.height + BUBBLE_GAP,
        width: bw,
        height: bh,
    };

    // Order candidates based on which edge the avatar is docked to so the bubble naturally
    // opens away from the screen edge or into free space.
    let candidates = match dock {
        Some(DockEdge::Right) => [left, top, bottom, right],
        Some(DockEdge::Left) => [right, top, bottom, left],
        Some(DockEdge::Bottom) => [top, left, right, bottom],
        Some(DockEdge::Top) => [bottom, left, right, top],
        None => [left, right, top, bottom],
    };

    for cand in candidates {
        let clamped = clamp_rect_to_display(cand, display);
        if !rects_intersect(clamped, avatar)
            && !obstacles.iter().any(|o| rects_intersect(clamped, *o))
        {
            return clamped;
        }
    }

    // Fallback: pick a clamped candidate that does not overlap the avatar itself.
    for cand in candidates {
        let clamped = clamp_rect_to_display(cand, display);
        if !rects_intersect(clamped, avatar) {
            return clamped;
        }
    }
    clamp_rect_to_display(candidates[0], display)
}

/// Which side of the avatar the companion chatbox is placed on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatboxSide {
    Left,
    Right,
    Above,
    Below,
}

impl ChatboxSide {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
            Self::Above => "above",
            Self::Below => "below",
        }
    }
}

/// Places the companion chatbox beside the avatar, preferring the right side, then the left,
/// then above/below; the result is clamped into `display`. The caller passes the window size
/// (including any transparent tail margin) used to choose the side when the card opens.
pub fn place_chatbox_near_avatar(
    avatar: ScreenRect,
    size: (f64, f64),
    display: ScreenRect,
) -> (ScreenRect, ChatboxSide) {
    let (rect, side) = if chatbox_side_fits(avatar, size, display, ChatboxSide::Right) {
        (
            chatbox_candidate(avatar, size, ChatboxSide::Right),
            ChatboxSide::Right,
        )
    } else if chatbox_side_fits(avatar, size, display, ChatboxSide::Left) {
        (
            chatbox_candidate(avatar, size, ChatboxSide::Left),
            ChatboxSide::Left,
        )
    } else if chatbox_side_fits(avatar, size, display, ChatboxSide::Above) {
        (
            chatbox_candidate(avatar, size, ChatboxSide::Above),
            ChatboxSide::Above,
        )
    } else if chatbox_side_fits(avatar, size, display, ChatboxSide::Below) {
        (
            chatbox_candidate(avatar, size, ChatboxSide::Below),
            ChatboxSide::Below,
        )
    } else {
        // Every side is tight: keep the widest preferred side and clamp it into the work area.
        (
            chatbox_candidate(avatar, size, ChatboxSide::Right),
            ChatboxSide::Right,
        )
    };
    (clamp_rect_to_display(rect, display), side)
}

/// The unclamped chatbox rect on `side` of `avatar`, with the tail gap kept clear.
fn chatbox_candidate(avatar: ScreenRect, size: (f64, f64), side: ChatboxSide) -> ScreenRect {
    let (width, height) = size;
    let gap = 10.0;
    let center_y = avatar.y + avatar.height * 0.5 - height * 0.5;
    let center_x = avatar.x + avatar.width * 0.5 - width * 0.5;
    match side {
        ChatboxSide::Right => ScreenRect {
            x: avatar.x + avatar.width + gap,
            y: center_y,
            width,
            height,
        },
        ChatboxSide::Left => ScreenRect {
            x: avatar.x - gap - width,
            y: center_y,
            width,
            height,
        },
        ChatboxSide::Above => ScreenRect {
            x: center_x,
            y: avatar.y - gap - height,
            width,
            height,
        },
        ChatboxSide::Below => ScreenRect {
            x: center_x,
            y: avatar.y + avatar.height + gap,
            width,
            height,
        },
    }
}

/// Whether the chatbox on `side` fits entirely inside `display`. Opening uses this to pick the
/// first side with room; following keeps that side while it still fits.
pub fn chatbox_side_fits(
    avatar: ScreenRect,
    size: (f64, f64),
    display: ScreenRect,
    side: ChatboxSide,
) -> bool {
    let r = chatbox_candidate(avatar, size, side);
    r.x >= display.x
        && r.y >= display.y
        && r.x + r.width <= display.x + display.width
        && r.y + r.height <= display.y + display.height
}

/// The side to keep while the open chatbox follows the cat: `preferred` while it still fits,
/// otherwise the first side with room. Keeping the open-time side avoids flipping the card back
/// and forth as the cat crosses a fit boundary.
pub fn follow_chatbox_side(
    avatar: ScreenRect,
    size: (f64, f64),
    display: ScreenRect,
    preferred: ChatboxSide,
) -> ChatboxSide {
    if chatbox_side_fits(avatar, size, display, preferred) {
        preferred
    } else {
        place_chatbox_near_avatar(avatar, size, display).1
    }
}

/// Places the chatbox on `side` of the avatar's current position, clamped into `display`. The
/// open card and `resize_panel` reuse it as the cat moves and the transcript grows.
pub fn place_chatbox_on_side(
    avatar: ScreenRect,
    size: (f64, f64),
    display: ScreenRect,
    side: ChatboxSide,
) -> ScreenRect {
    clamp_rect_to_display(chatbox_candidate(avatar, size, side), display)
}

/// Returns `true` only when `cursor` lies over the cat's visible body ellipse inside the
/// `72 × 72` avatar window so transparent corners/borders remain 100% click-through.
pub fn is_cursor_over_avatar_body(cursor: (f64, f64), avatar_rect: ScreenRect) -> bool {
    let cx = avatar_rect.x + avatar_rect.width * 0.5;
    let cy = avatar_rect.y + avatar_rect.height * 0.54;
    let rx = (avatar_rect.width * 0.34).max(1.0);
    let ry = (avatar_rect.height * 0.36).max(1.0);
    let dx = (cursor.0 - cx) / rx;
    let dy = (cursor.1 - cy) / ry;
    dx * dx + dy * dy <= 1.0
}

/// Whether `cursor` is within `distance` logical pixels of the avatar window. The companion
/// loop keeps its fast hit-testing cadence inside this ring and slows down outside it, so a
/// pointer approaching the cat is sampled before it reaches the body.
pub fn is_cursor_near_avatar(cursor: (f64, f64), avatar_rect: ScreenRect, distance: f64) -> bool {
    let dx = (avatar_rect.x - cursor.0)
        .max(cursor.0 - (avatar_rect.x + avatar_rect.width))
        .max(0.0);
    let dy = (avatar_rect.y - cursor.1)
        .max(cursor.1 - (avatar_rect.y + avatar_rect.height))
        .max(0.0);
    dx.hypot(dy) <= distance.max(0.0)
}

fn rects_intersect(a: ScreenRect, b: ScreenRect) -> bool {
    a.x < b.x + b.width && b.x < a.x + a.width && a.y < b.y + b.height && b.y < a.y + a.height
}

#[cfg(test)]
mod tests {
    use super::*;
    use ambient_rt::api::HighlightRequest;

    fn rect(x: f64, y: f64, width: f64, height: f64) -> ScreenRect {
        ScreenRect {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn dpi_and_normalized_rect_conversions_are_exact() {
        let display = rect(-1440.0, 25.0, 1440.0, 875.0);
        let norm = Rect {
            x: 0.5,
            y: 0.2,
            width: 0.25,
            height: 0.4,
        };
        let logical = normalize_to_screen_rect(norm, display);
        assert_eq!(logical, rect(-720.0, 200.0, 360.0, 350.0));
        assert_eq!(logical_to_physical_pos(logical, 2.0), (-1440, 400));
        assert_eq!(logical_to_physical_size(logical, 2.0), (720, 700));
    }

    #[test]
    fn bubble_placement_flips_away_from_display_edges_and_working_set_obstacles() {
        let display = rect(0.0, 0.0, 1920.0, 1080.0);
        // Avatar is flush with the right edge of the display -> bubble must flip to the left.
        let avatar_right = rect(1860.0, 400.0, 48.0, 48.0);
        let placed = place_bubble_near_avatar(
            avatar_right,
            BUBBLE_SIZE,
            Some(DockEdge::Right),
            display,
            &[],
        );
        assert!(placed.x + placed.width <= avatar_right.x);
        assert!(!rects_intersect(placed, avatar_right));

        // If an obstacle occupies the left side at the avatar's row, bubble flips to top/bottom.
        let left_obstacle = rect(1500.0, 395.0, 355.0, 58.0);
        let placed_avoiding = place_bubble_near_avatar(
            avatar_right,
            BUBBLE_SIZE,
            Some(DockEdge::Right),
            display,
            &[left_obstacle],
        );
        assert!(!rects_intersect(placed_avoiding, avatar_right));
        assert!(!rects_intersect(placed_avoiding, left_obstacle));
    }

    #[test]
    fn set_rules_updates_the_persona_bubble_quota() {
        let mut coord = CompanionCoordinator::new();
        coord.set_rules(
            &DebounceRules::default(),
            &PersonaRules {
                bubble_comments_per_session: 2,
                ..PersonaRules::default()
            },
        );
        let display = rect(0.0, 0.0, 1920.0, 1080.0);
        let windows = vec![WindowFrame {
            rect: rect(100.0, 100.0, 800.0, 600.0),
            app: "IDE".into(),
        }];
        coord.tick(1_000, display, (200.0, 200.0), &windows, Some("IDE"), None);
        let bubble = |text: &str| {
            let mut result = AnalysisResult::of("IDE", OutputGrade::Bubble);
            result.text = Some(text.into());
            result.persona = Some("muse".into());
            result
        };
        coord.submit_analysis(1_000, bubble("first"), None);
        let step = coord.submit_analysis(2_000, bubble("second"), None);
        assert!(step.bubble_view.visible);
        assert_eq!(
            step.bubble_view.text, "second",
            "a raised quota lets a second persona bubble through"
        );
    }

    #[test]
    fn snooze_suppresses_bubbles_for_five_minutes_then_recovers() {
        let mut coord = CompanionCoordinator::new();
        let display = rect(0.0, 0.0, 1920.0, 1080.0);
        let windows = vec![WindowFrame {
            rect: rect(100.0, 100.0, 800.0, 600.0),
            app: "IDE".into(),
        }];
        coord.tick(1_000, display, (200.0, 200.0), &windows, Some("IDE"), None);

        let mut res = AnalysisResult::of("IDE", OutputGrade::Bubble);
        res.text = Some("Check line 42".into());
        res.animation = Some("curious".into());
        let step = coord.submit_analysis(1_000, res.clone(), None);
        assert!(step.bubble_view.visible);
        assert_eq!(step.bubble_view.text, "Check line 42");

        // User clicks Snooze -> bubble hides and snooze is active for 300,000 ms.
        assert_eq!(
            coord.handle_bubble_action(1_500, BubbleAction::Snooze),
            None
        );
        assert!(coord.is_snoozed(1_500));
        assert!(!coord.bubble_view(1_500).visible);

        // At t = 100_000 ms (still inside 5-min snooze), a new Bubble downgrades to Animation.
        let suppressed = coord.submit_analysis(100_000, res.clone(), None);
        assert!(!suppressed.bubble_view.visible);
        assert_eq!(suppressed.avatar_view.animation, "curious");

        // At t = 302_000 ms (past 5-min snooze), bubbles show again.
        coord.tick(
            302_000,
            display,
            (200.0, 200.0),
            &windows,
            Some("IDE"),
            None,
        );
        assert!(!coord.is_snoozed(302_000));
        let recovered = coord.submit_analysis(302_000, res, None);
        assert!(recovered.bubble_view.visible);
    }

    #[test]
    fn expand_action_clears_overlays_and_returns_bubble_text_for_prefill() {
        let mut coord = CompanionCoordinator::new();
        let display = rect(0.0, 0.0, 1920.0, 1080.0);
        let windows = vec![WindowFrame {
            rect: rect(100.0, 100.0, 800.0, 600.0),
            app: "IDE".into(),
        }];
        coord.tick(1_000, display, (200.0, 200.0), &windows, Some("IDE"), None);

        let mut res = AnalysisResult::of("IDE", OutputGrade::Bubble);
        res.text = Some("Null check missing on user_id".into());
        res.highlight = Some(HighlightRequest {
            target: rect(200.0, 250.0, 180.0, 28.0),
            label: Some("user_id".into()),
            ttl_ms: 5_000,
        });
        let step = coord.submit_analysis(1_000, res, None);
        assert!(step.bubble_view.visible);
        assert!(step.highlight_view.visible);
        assert!(step.highlight_rect.is_some());

        let expanded = coord.handle_bubble_action(1_200, BubbleAction::Expand);
        assert_eq!(
            expanded,
            Some((
                "Null check missing on user_id".to_string(),
                BubbleOrigin::Proactive
            ))
        );
        assert!(!coord.bubble_view(1_200).visible);
        assert!(!coord.highlight_view().visible);
    }

    #[test]
    fn an_answer_bubble_keeps_its_origin_through_expand() {
        let mut coord = CompanionCoordinator::new();
        let mut res = AnalysisResult::of("IDE", OutputGrade::Bubble);
        res.text = Some("The build is green again".into());
        coord.submit_analysis_as(1_000, res, None, BubbleOrigin::Answer);
        assert!(coord.bubble_view(1_200).visible);

        let expanded = coord.handle_bubble_action(1_200, BubbleAction::Expand);
        assert_eq!(
            expanded,
            Some(("The build is green again".to_string(), BubbleOrigin::Answer)),
            "the answer summary must not be mistaken for a proactive remark"
        );
    }

    #[test]
    fn an_expired_bubble_reports_its_origin_once() {
        let display = ScreenRect {
            x: 0.0,
            y: 0.0,
            width: 1440.0,
            height: 900.0,
        };
        let mut coord = CompanionCoordinator::new();
        let mut res = AnalysisResult::of("IDE", OutputGrade::Bubble);
        res.text = Some("Worth a look".into());
        coord.submit_analysis_as(1_000, res, None, BubbleOrigin::Proactive);
        assert_eq!(
            coord.take_expired_bubble(),
            None,
            "a live bubble has not expired"
        );

        // Any TTL has passed at this point; the tick drops the bubble and reports it.
        coord.tick(10_000_000, display, (10.0, 10.0), &[], None, None);
        assert_eq!(
            coord.take_expired_bubble(),
            Some(BubbleOrigin::Proactive),
            "an expiry the gate did not release is ignored"
        );
        assert_eq!(
            coord.take_expired_bubble(),
            None,
            "the expiry is reported once, not on every tick"
        );

        // An answer bubble's expiry belongs to the conversation, not to the proactive gate.
        let mut coord = CompanionCoordinator::new();
        let mut res = AnalysisResult::of("IDE", OutputGrade::Bubble);
        res.text = Some("The build is green again".into());
        coord.submit_analysis_as(1_000, res, None, BubbleOrigin::Answer);
        coord.tick(10_000_000, display, (10.0, 10.0), &[], None, None);
        assert_eq!(coord.take_expired_bubble(), Some(BubbleOrigin::Answer));
    }

    #[test]
    fn an_unplaced_bubble_can_be_withdrawn_before_its_ttl() {
        let coord = &mut CompanionCoordinator::new();
        let mut res = AnalysisResult::of("IDE", OutputGrade::Bubble);
        res.text = Some("Worth a look".into());
        coord.submit_analysis_as(1_000, res, None, BubbleOrigin::Proactive);
        assert!(
            !coord.discard_bubble(BubbleOrigin::Proactive, "another line"),
            "a different text is not withdrawn"
        );
        assert!(coord.bubble_view(2_000).visible, "the live bubble stays");
        assert!(coord.discard_bubble(BubbleOrigin::Proactive, "Worth a look"));
        assert!(
            !coord.bubble_view(2_000).visible,
            "the withdrawn bubble cannot be shown on a later tick"
        );
        // With nothing left, its TTL cannot expire as an ignore the user never caused.
        let display = ScreenRect {
            x: 0.0,
            y: 0.0,
            width: 1440.0,
            height: 900.0,
        };
        coord.tick(10_000_000, display, (10.0, 10.0), &[], None, None);
        assert_eq!(coord.take_expired_bubble(), None);
    }

    #[test]
    fn a_proactive_bubble_is_taken_when_the_workspace_changes() {
        let coord = &mut CompanionCoordinator::new();
        let mut res = AnalysisResult::of("IDE", OutputGrade::Bubble);
        res.text = Some("Worth a look".into());
        coord.submit_analysis_as(1_000, res, None, BubbleOrigin::Proactive);
        assert_eq!(
            coord.take_proactive_bubble(1_100).as_deref(),
            Some("Worth a look")
        );
        assert!(
            !coord.bubble_view(2_000).visible,
            "the remark about the old workspace is gone"
        );
        assert_eq!(coord.take_proactive_bubble(1_100), None);

        // An answer bubble belongs to the open conversation; a focus change leaves it alone.
        let mut answer = AnalysisResult::of("IDE", OutputGrade::Bubble);
        answer.text = Some("Done".into());
        coord.submit_analysis_as(2_000, answer, None, BubbleOrigin::Answer);
        assert_eq!(coord.take_proactive_bubble(2_100), None);
        assert!(coord.bubble_view(3_000).visible);
    }

    #[test]
    fn an_expired_proactive_bubble_is_not_reoffered_as_a_draft() {
        let coord = &mut CompanionCoordinator::new();
        let mut res = AnalysisResult::of("IDE", OutputGrade::Bubble);
        res.text = Some("Worth a look".into());
        coord.submit_analysis_as(1_000, res, None, BubbleOrigin::Proactive);
        // The TTL passed before the epoch change: the remark is not migrated, and the tick still
        // reports the expiry so the gate counts it as ignored.
        assert_eq!(coord.take_proactive_bubble(10_000_000), None);
        let display = ScreenRect {
            x: 0.0,
            y: 0.0,
            width: 1440.0,
            height: 900.0,
        };
        coord.tick(10_000_000, display, (10.0, 10.0), &[], None, None);
        assert_eq!(coord.take_expired_bubble(), Some(BubbleOrigin::Proactive));
    }

    #[test]
    fn a_policy_change_drops_a_proactive_bubble_without_keeping_its_text() {
        let coord = &mut CompanionCoordinator::new();
        let mut res = AnalysisResult::of("IDE", OutputGrade::Bubble);
        res.text = Some("Worth a look".into());
        coord.submit_analysis_as(1_000, res, None, BubbleOrigin::Proactive);
        coord.drop_proactive_bubble();
        assert!(!coord.bubble_view(1_100).visible);
        assert_eq!(
            coord.take_proactive_bubble(1_100),
            None,
            "the revoked remark is not handed to the tray either"
        );

        let mut answer = AnalysisResult::of("IDE", OutputGrade::Bubble);
        answer.text = Some("Done".into());
        coord.submit_analysis_as(2_000, answer, None, BubbleOrigin::Answer);
        coord.drop_proactive_bubble();
        assert!(
            coord.bubble_view(2_100).visible,
            "an answer bubble belongs to the conversation and stays"
        );
    }

    #[test]
    fn idle_cat_cycles_through_grooming_and_napping_and_wakes_on_activity() {
        let mut coord = CompanionCoordinator::new();
        let display = rect(0.0, 0.0, 1920.0, 1080.0);
        let windows = vec![WindowFrame {
            rect: rect(100.0, 100.0, 800.0, 600.0),
            app: "IDE".into(),
        }];

        // Initial tick moves the cat to dock; let move animation expire at t = 2_000.
        coord.tick(1_000, display, (200.0, 200.0), &windows, Some("IDE"), None);
        let settled = coord.tick(2_000, display, (200.0, 200.0), &windows, Some("IDE"), None);
        assert_eq!(settled.avatar_view.animation, "idle");

        // After ~8.5s of stillness (2_000 + 8_500 = 10_500), the cat cleans its fur ("grooming").
        let grooming = coord.tick(10_500, display, (200.0, 200.0), &windows, Some("IDE"), None);
        assert_eq!(grooming.avatar_view.animation, "grooming");

        // After >= 26s of undisturbed stillness (2_000 + 27_000 = 29_000), the cat curls up ("napping").
        let napping = coord.tick(29_000, display, (200.0, 200.0), &windows, Some("IDE"), None);
        assert_eq!(napping.avatar_view.animation, "napping");

        // Active user click wakes the cat up with a happy nod.
        coord.record_interaction(29_500, "IDE", InteractionKind::Click);
        assert_eq!(coord.avatar_view().animation, "nod");
    }

    #[test]
    fn motion_controller_accelerates_smoothly_selects_walk_or_run_and_lands_cleanly() {
        let mut ctrl = AvatarMotionController::new();
        // First placement snaps directly without walking from (0, 0).
        assert!(ctrl.set_target((800.0, 500.0), Some(DockEdge::Right)));
        assert!(!ctrl.is_gliding());

        // Short move (80pt left) -> walks left without teleporting on frame 1.
        assert!(!ctrl.set_target((720.0, 500.0), Some(DockEdge::Right)));
        assert!(ctrl.is_gliding());
        let first = ctrl.step(16).expect("motion frame");
        assert_eq!(first.facing, -1);
        assert_eq!(first.gait, Some("walking"));
        // Frame 1 moves a gentle sub-4pt step, never a 28% teleport.
        assert!((800.0 - first.pos.0) < 6.0);

        for _ in 0..120 {
            ctrl.step(16);
        }
        let landed = ctrl.step(16).expect("landed frame");
        assert_eq!(landed.pos, (720.0, 500.0));
        assert_eq!(landed.gait, None);
        assert_eq!(landed.speed, 0);

        // Long move (500pt right) -> accelerates into "running", then decelerates into "walking", then lands.
        ctrl.set_target((1220.0, 500.0), Some(DockEdge::Left));
        let mut saw_running = false;
        let mut saw_landing_walk = false;
        for _ in 0..200 {
            let f = ctrl.step(16).expect("frame");
            assert_eq!(f.facing, 1);
            if f.gait == Some("running") {
                saw_running = true;
            } else if saw_running && f.gait == Some("walking") {
                saw_landing_walk = true;
            }
            if f.gait.is_none() {
                break;
            }
        }
        assert!(saw_running, "long move must enter running gait");
        assert!(
            saw_landing_walk,
            "cat must decelerate from running to walking before landing"
        );
    }

    #[test]
    fn avatar_hit_test_excludes_transparent_corners_and_accepts_cat_body() {
        let avatar = rect(100.0, 200.0, 72.0, 72.0);
        // Center of the cat body is interactive.
        assert!(is_cursor_over_avatar_body((136.0, 238.0), avatar));
        // Transparent outer corners inside the 72x72 window must remain click-through.
        assert!(!is_cursor_over_avatar_body((102.0, 202.0), avatar));
        assert!(!is_cursor_over_avatar_body((170.0, 202.0), avatar));
        assert!(!is_cursor_over_avatar_body((102.0, 270.0), avatar));
        assert!(!is_cursor_over_avatar_body((170.0, 270.0), avatar));
    }

    #[test]
    fn pointer_proximity_uses_a_ring_around_the_avatar_window() {
        let avatar = rect(100.0, 200.0, 72.0, 72.0);
        // The body and the window itself are near.
        assert!(is_cursor_near_avatar((136.0, 238.0), avatar, 200.0));
        assert!(is_cursor_near_avatar((100.0, 200.0), avatar, 200.0));
        // Exactly the ring's edge still counts; one pixel further does not.
        assert!(is_cursor_near_avatar((372.0, 236.0), avatar, 200.0));
        assert!(!is_cursor_near_avatar((373.0, 236.0), avatar, 200.0));
        // Diagonally, the ring is a circle: 150px out on each axis is ~212px away.
        assert!(!is_cursor_near_avatar((322.0, 422.0), avatar, 200.0));
        assert!(is_cursor_near_avatar((300.0, 400.0), avatar, 200.0));
        // A negative distance never matches a point outside the window.
        assert!(!is_cursor_near_avatar((0.0, 0.0), avatar, -1.0));
    }

    #[test]
    fn tracked_highlight_follows_window_movement_across_ticks() {
        let mut coord = CompanionCoordinator::new();
        let display = rect(0.0, 0.0, 1920.0, 1080.0);
        let windows_t0 = vec![WindowFrame {
            rect: rect(100.0, 100.0, 800.0, 600.0),
            app: "IDE".into(),
        }];
        coord.tick(
            1_000,
            display,
            (200.0, 200.0),
            &windows_t0,
            Some("IDE"),
            None,
        );

        let mut res = AnalysisResult::of("IDE", OutputGrade::Bubble);
        res.text = Some("Check highlight".into());
        res.highlight = Some(HighlightRequest {
            target: rect(200.0, 250.0, 180.0, 28.0),
            label: None,
            ttl_ms: 5_000,
        });
        let step0 = coord.submit_analysis(1_000, res, None);
        let initial_hl = step0.highlight_rect.expect("highlight rect");

        // Move the IDE window by (+45, +30) without passing an explicit tracked_highlight.
        let windows_t1 = vec![WindowFrame {
            rect: rect(145.0, 130.0, 800.0, 600.0),
            app: "IDE".into(),
        }];
        let step1 = coord.tick(
            1_500,
            display,
            (200.0, 200.0),
            &windows_t1,
            Some("IDE"),
            None,
        );
        let moved_hl = step1.highlight_rect.expect("moved highlight rect");
        assert!((moved_hl.x - (initial_hl.x + 45.0)).abs() < 1e-6);
        assert!((moved_hl.y - (initial_hl.y + 30.0)).abs() < 1e-6);
    }

    #[test]
    fn analysis_input_converts_and_escalates_to_raised_chatbox() {
        let mut coord = CompanionCoordinator::new();
        let input = CompanionAnalysisInput {
            scene: None,
            grade: OutputGrade::Bubble,
            text: Some("Explain this warning".into()),
            persona: None,
            animation: Some("curious".into()),
            duration_ms: Some(500),
            ttl_ms: Some(4_000),
            highlight: None,
            escalation: Some(OutputGrade::RaisedChatbox),
        };
        let default_scene = coord.active_scene();
        let (result, escalation) = input.into_analysis(&default_scene);
        let step = coord.submit_analysis(2_000, result, escalation);
        assert_eq!(
            step.raise_chatbox,
            Some(Some("Explain this warning".to_string()))
        );
        coord.dismiss_chatbox();
    }

    #[test]
    fn chatbox_prefers_the_side_with_room_and_clamps_to_the_work_area() {
        let display = rect(0.0, 0.0, 1920.0, 1080.0);
        // Avatar mid-screen: the chatbox opens to the right.
        let (placed, side) =
            place_chatbox_near_avatar(rect(300.0, 400.0, 72.0, 72.0), (460.0, 200.0), display);
        assert_eq!(side, ChatboxSide::Right);
        assert_eq!(placed.x, 382.0);
        assert_eq!(placed.y, 336.0);

        // Avatar flush with the right edge: flip left.
        let (placed, side) =
            place_chatbox_near_avatar(rect(1840.0, 400.0, 72.0, 72.0), (460.0, 200.0), display);
        assert_eq!(side, ChatboxSide::Left);
        assert_eq!(placed.x, 1370.0);

        // No horizontal room on either side: use vertical space.
        let narrow = rect(0.0, 0.0, 520.0, 1080.0);
        let (placed, side) =
            place_chatbox_near_avatar(rect(224.0, 400.0, 72.0, 72.0), (460.0, 200.0), narrow);
        assert_eq!(side, ChatboxSide::Above);
        assert_eq!(placed.y, 190.0);
        assert!(placed.x >= narrow.x && placed.x + placed.width <= narrow.x + narrow.width);

        // Negative-origin display stays inside its work area.
        let negative = rect(-1600.0, -200.0, 1600.0, 900.0);
        let (placed, _) =
            place_chatbox_near_avatar(rect(-440.0, 200.0, 72.0, 72.0), (460.0, 200.0), negative);
        assert!(placed.x >= negative.x && placed.x + placed.width <= negative.x + negative.width);
        assert!(placed.y >= negative.y && placed.y + placed.height <= negative.y + negative.height);
    }

    #[test]
    fn chatbox_rect_moves_with_the_avatar() {
        let display = rect(0.0, 0.0, 1920.0, 1080.0);
        let size = (460.0, 200.0);
        let before = place_chatbox_on_side(
            rect(300.0, 400.0, 72.0, 72.0),
            size,
            display,
            ChatboxSide::Right,
        );
        let after = place_chatbox_on_side(
            rect(400.0, 430.0, 72.0, 72.0),
            size,
            display,
            ChatboxSide::Right,
        );
        assert_eq!(after.x - before.x, 100.0);
        assert_eq!(after.y - before.y, 30.0);
    }

    #[test]
    fn following_keeps_the_open_side_until_it_no_longer_fits() {
        let display = rect(0.0, 0.0, 1920.0, 1080.0);
        let size = (460.0, 200.0);
        // Mid-screen: a left side chosen at open is kept even though opening would prefer right.
        assert_eq!(
            follow_chatbox_side(
                rect(600.0, 400.0, 72.0, 72.0),
                size,
                display,
                ChatboxSide::Left
            ),
            ChatboxSide::Left
        );
        // Flush with the right edge: right no longer fits, so the card flips left.
        assert_eq!(
            follow_chatbox_side(
                rect(1840.0, 400.0, 72.0, 72.0),
                size,
                display,
                ChatboxSide::Right
            ),
            ChatboxSide::Left
        );
    }

    #[test]
    fn avatar_click_reaction_nods_without_moving_the_cat() {
        let mut coord = CompanionCoordinator::new();
        let before = coord.avatar_rect();
        coord.react_to_open(5_000);
        assert_eq!(coord.avatar_view().animation, "nod");
        assert_eq!(coord.avatar_rect(), before);
    }

    #[test]
    fn the_open_chatbox_freezes_the_cat_faces_it_and_shows_typing() {
        let display = rect(0.0, 0.0, 1920.0, 1080.0);
        let mut coord = CompanionCoordinator::new();
        let before = coord.avatar_rect();
        coord.set_chatbox(Some(ChatboxSide::Right));
        coord.react_to_open(1_000);
        coord.set_chat_activity(Some("typing"));

        // Past the opening nod, the settled cat faces the panel and never moves away from it.
        let settled = coord.tick(
            1_000 + INTERACTION_PULSE_MS + 1,
            display,
            (10.0, 10.0),
            &[],
            None,
            None,
        );
        assert_eq!(settled.avatar_rect, before);
        assert_eq!(settled.avatar_view.animation, "typing");
        assert_eq!(settled.avatar_view.facing, 1);
        assert_eq!(settled.avatar_view.speed, 0);

        // Closing ends the conversation animation; ordinary idle upkeep resumes.
        coord.set_chatbox(None);
        assert_eq!(coord.avatar_view().animation, "idle");
    }

    #[test]
    fn a_side_flip_turns_the_attended_cat_without_re_attending_it() {
        let display = rect(0.0, 0.0, 1920.0, 1080.0);
        let mut coord = CompanionCoordinator::new();
        coord.set_chatbox(Some(ChatboxSide::Right));
        coord.set_chatbox_attended(false);
        assert!(!coord.is_chatbox_attended(1_000));

        // The card flipped while the user was away: the next attendance must face the new side,
        // but the flip itself must not count as the user returning.
        coord.set_chatbox_side(ChatboxSide::Left);
        assert!(!coord.is_chatbox_attended(1_000));

        coord.set_chatbox_attended(true);
        let step = coord.tick(1_100, display, (10.0, 10.0), &[], None, None);
        assert_eq!(step.avatar_view.facing, -1);

        // A closed chatbox ignores a stray side update.
        coord.set_chatbox(None);
        coord.set_chatbox_side(ChatboxSide::Right);
        assert!(!coord.is_chatbox_open());
    }

    #[test]
    fn an_unattended_chatbox_lets_the_cat_move_and_re_attending_freezes_it() {
        let display = rect(0.0, 0.0, 1920.0, 1080.0);
        let mut coord = CompanionCoordinator::new();
        coord.set_chatbox(Some(ChatboxSide::Right));
        let attended = coord.tick(1_000, display, (10.0, 10.0), &[], None, None);
        assert_eq!(attended.avatar_view.facing, 1);

        // The user clicked elsewhere: the panel stays open, but the cat is no longer pinned to it.
        coord.set_chatbox_attended(false);
        assert!(coord.is_chatbox_open());
        assert!(!coord.is_chatbox_attended(1_050));
        let moving = coord.sync_live_motion(1_100, Some("walking"), -1, 240);
        assert_eq!(moving.facing, -1);
        assert_eq!(moving.speed, 240);

        // Returning attention freezes the cat where it is, facing the card, without moving it.
        coord.set_chatbox_attended(true);
        coord.set_chat_activity(Some("typing"));
        let before = coord.avatar_rect();
        let typing = coord.tick(1_200, display, (10.0, 10.0), &[], None, None);
        assert_eq!(typing.avatar_rect, before);
        assert_eq!(typing.avatar_view.animation, "typing");
        let out = coord.sync_live_motion(1_300, Some("walking"), -1, 240);
        assert_eq!(out.facing, 1);
        assert_eq!(out.animation, "typing");
        assert_eq!(out.speed, 0);

        // Closing still clears attendance and the conversation animation.
        coord.set_chatbox(None);
        assert!(!coord.is_chatbox_open());
        assert!(!coord.is_chatbox_attended(1_300));
    }

    #[test]
    fn conversation_poses_do_not_survive_lost_attention() {
        let display = rect(0.0, 0.0, 1920.0, 1080.0);
        let mut coord = CompanionCoordinator::new();
        coord.set_chatbox(Some(ChatboxSide::Right));
        coord.set_chat_activity(Some("typing"));
        let attended = coord.tick(1_000, display, (10.0, 10.0), &[], None, None);
        assert_eq!(attended.avatar_view.animation, "typing");

        // The answer is still pending when attention leaves: `typing` must not stay on screen.
        coord.set_chatbox_attended(false);
        let walking = coord.sync_live_motion(1_100, Some("walking"), -1, 240);
        assert_eq!(walking.animation, "walking");
        assert_eq!(walking.facing, -1);
        let idle = coord.sync_live_motion(1_200, None, -1, 0);
        assert!(
            !matches!(idle.animation.as_str(), "typing" | "nod"),
            "unattended cat kept the conversation pose: {}",
            idle.animation
        );

        // A tick without a motion frame also drops the pose rather than freezing it forever.
        coord.set_chatbox_attended(true);
        let typing_again = coord.tick(1_250, display, (10.0, 10.0), &[], None, None);
        assert_eq!(typing_again.avatar_view.animation, "typing");
        coord.set_chatbox_attended(false);
        let ticked = coord.tick(1_300, display, (10.0, 10.0), &[], None, None);
        assert!(
            !matches!(ticked.avatar_view.animation.as_str(), "typing" | "nod"),
            "unattended tick kept the conversation pose: {}",
            ticked.avatar_view.animation
        );
    }

    #[test]
    fn click_and_scroll_reactions_keep_their_pulse_when_unattended() {
        let display = rect(0.0, 0.0, 1920.0, 1080.0);
        let mut coord = CompanionCoordinator::new();
        coord.record_interaction(1_000, "com.app", InteractionKind::Click);
        assert_eq!(coord.avatar_view().animation, "nod");
        let still = coord.sync_live_motion(1_100, None, 1, 0);
        assert_eq!(still.animation, "nod", "a settled motion frame cut the nod");
        let ticked = coord.tick(1_150, display, (10.0, 10.0), &[], None, None);
        assert_eq!(ticked.avatar_view.animation, "nod", "a tick cut the nod");

        // Scroll reuses `typing` as a timed reaction, not a pending conversation pose.
        let mut coord = CompanionCoordinator::new();
        coord.record_interaction(2_000, "com.app", InteractionKind::HoverScroll);
        assert_eq!(coord.avatar_view().animation, "typing");
        let still = coord.sync_live_motion(2_100, None, 1, 0);
        assert_eq!(
            still.animation, "typing",
            "a settled motion frame cut the reaction"
        );

        // After the pulse the reaction ends and ordinary rest resumes.
        let expired = coord.tick(
            2_000 + INTERACTION_PULSE_MS,
            display,
            (10.0, 10.0),
            &[],
            None,
            None,
        );
        assert_ne!(expired.avatar_view.animation, "typing");
    }

    #[test]
    fn panel_input_keeps_the_chatbox_attended_for_a_short_grace() {
        let mut coord = CompanionCoordinator::new();
        coord.set_chatbox(Some(ChatboxSide::Right));
        coord.set_chatbox_attended(false);
        assert!(!coord.is_chatbox_attended(1_000));

        coord.note_chatbox_input(1_000);
        assert!(coord.is_chatbox_attended(1_000));
        assert!(coord.is_chatbox_attended(1_000 + CHATBOX_INPUT_GRACE_MS - 1));
        assert!(!coord.is_chatbox_attended(1_000 + CHATBOX_INPUT_GRACE_MS));

        // A closed panel ignores stray activity.
        coord.set_chatbox(None);
        coord.note_chatbox_input(2_000);
        assert!(!coord.is_chatbox_attended(2_000));
    }

    #[test]
    fn the_frozen_chatbox_keeps_the_cat_on_the_display_it_settled_on() {
        let left = rect(0.0, 0.0, 1920.0, 1080.0);
        let right = rect(1920.0, 0.0, 1920.0, 1080.0);
        let mut coord = CompanionCoordinator::new();
        let size = (coord.avatar_rect().width, coord.avatar_rect().height);
        let settled = rect(1800.0, 300.0, size.0, size.1);
        coord.place_avatar_at(settled);
        coord.set_chatbox(Some(ChatboxSide::Left));

        // Focus moves to a window on the other display, so the tick reports that monitor.
        let step = coord.tick(1_000, right, (3_000.0, 500.0), &[], None, None);
        assert_eq!(
            (step.avatar_rect.x, step.avatar_rect.y),
            (settled.x, settled.y),
            "the settled cat must not be clamped onto the focused window's display"
        );
        assert!(step.avatar_rect.x + step.avatar_rect.width <= left.x + left.width);

        // Once attention leaves the input the open panel no longer pins the cat, so a tick on the
        // other display may follow it normally.
        coord.set_chatbox_attended(false);
        let free = coord.tick(1_100, right, (3_000.0, 500.0), &[], None, None);
        assert!(free.avatar_rect.x >= right.x);

        // Closing without attention still ends the conversation cleanly.
        coord.set_chatbox(None);
        assert!(!coord.is_chatbox_open());
    }

    #[test]
    fn settling_stops_an_in_flight_walk_at_the_displayed_position() {
        let mut motion = AvatarMotionController::new();
        assert!(motion.set_target((300.0, 200.0), None));
        motion.set_target((900.0, 600.0), Some(DockEdge::Right));
        let mut displayed = (0.0, 0.0);
        for _ in 0..5 {
            displayed = motion.step(16).expect("walk is in flight").pos;
        }
        assert!(
            displayed.0 < 900.0,
            "the cat had not reached its destination"
        );

        motion.settle_at(displayed);
        let frame = motion.step(16).expect("a settled frame");
        assert_eq!(frame.pos, displayed);
        assert!(!frame.moved);
        assert_eq!(frame.speed, 0);
        assert!(!motion.is_gliding());
    }

    #[test]
    fn teleport_gate_requires_a_stable_long_cross_display_target_and_cools_down() {
        let destination_display = rect(1920.0, 0.0, 1920.0, 1080.0);
        let target = (3000.0, 500.0);
        let mut gate = TeleportGate::default();

        // Same-display legs and short cross-display hops keep walking.
        assert_eq!(
            gate.update(1_000, false, 500.0, destination_display, target),
            TeleportDecision::None
        );
        assert_eq!(
            gate.update(1_100, true, 50.0, destination_display, target),
            TeleportDecision::None
        );

        // A long cross-display destination is held while it settles, then teleports.
        assert_eq!(
            gate.update(1_200, true, 500.0, destination_display, target),
            TeleportDecision::Hold
        );
        assert_eq!(
            gate.update(1_300, true, 500.0, destination_display, target),
            TeleportDecision::Hold
        );
        assert_eq!(
            gate.update(1_420, true, 500.0, destination_display, target),
            TeleportDecision::Teleport
        );

        // A second teleport is rate-limited even when the destination is already stable.
        gate.mark_teleported(1_420);
        assert_eq!(
            gate.update(1_500, true, 500.0, destination_display, target),
            TeleportDecision::Hold
        );
        assert_eq!(
            gate.update(1_700, true, 500.0, destination_display, target),
            TeleportDecision::Hold
        );
        assert_eq!(
            gate.update(3_500, true, 500.0, destination_display, target),
            TeleportDecision::Teleport
        );

        // A moving destination restarts the stable window instead of teleporting to a stale spot.
        let mut moving = TeleportGate::default();
        assert_eq!(
            moving.update(1_000, true, 500.0, destination_display, target),
            TeleportDecision::Hold
        );
        assert_eq!(
            moving.update(1_100, true, 500.0, destination_display, target),
            TeleportDecision::Hold
        );
        assert_eq!(
            moving.update(1_200, true, 500.0, destination_display, (3500.0, 500.0)),
            TeleportDecision::Hold
        );
        assert_eq!(
            moving.update(1_300, true, 500.0, destination_display, (3500.0, 500.0)),
            TeleportDecision::Hold
        );
        assert_eq!(
            moving.update(1_450, true, 500.0, destination_display, (3500.0, 500.0)),
            TeleportDecision::Teleport
        );
    }

    #[test]
    fn teleport_phases_swap_once_and_finish_in_a_curious_beat() {
        let mut coord = CompanionCoordinator::new();
        let source = rect(100.0, 100.0, AVATAR_SIZE.0, AVATAR_SIZE.1);
        let destination = rect(2_500.0, 300.0, AVATAR_SIZE.0, AVATAR_SIZE.1);
        let source_display = rect(0.0, 0.0, 1920.0, 1080.0);
        let target_display = rect(1920.0, 0.0, 1920.0, 1080.0);
        let started = 1_000;

        let step = coord.begin_teleport(
            started,
            source,
            destination,
            source_display,
            target_display,
            1,
        );
        assert_eq!(step.avatar_view.animation, "teleport-out");
        assert_eq!(step.avatar_view.speed, 0);
        assert_eq!(step.avatar_view.facing, 1);
        assert_eq!(coord.avatar_rect(), source);
        assert!(coord.is_teleporting());

        // The slow geometry tick must not move the cat while the departure plays.
        let ticked = coord.tick(started + 10, target_display, (10.0, 10.0), &[], None, None);
        assert_eq!(ticked.avatar_view.animation, "teleport-out");
        assert_eq!(ticked.avatar_rect, source);
        assert_eq!(
            coord.sync_live_motion(started + 10, Some("running"), 1, 480),
            step.avatar_view
        );

        assert_eq!(
            coord.poll_teleport(started + TELEPORT_OUT_MS - 1),
            TeleportAction::None
        );
        match coord.poll_teleport(started + TELEPORT_OUT_MS) {
            TeleportAction::Swap {
                destination: swapped,
                step,
            } => {
                assert_eq!(swapped, destination);
                assert_eq!(step.avatar_view.animation, "teleport-in");
            }
            other => panic!("expected a swap, got {other:?}"),
        }
        assert_eq!(coord.avatar_rect(), destination);
        assert_eq!(
            coord.poll_teleport(started + TELEPORT_OUT_MS + TELEPORT_IN_MS - 1),
            TeleportAction::None
        );
        match coord.poll_teleport(started + TELEPORT_OUT_MS + TELEPORT_IN_MS) {
            TeleportAction::Complete { step } => {
                assert_eq!(step.avatar_view.animation, "curious");
                assert_eq!(step.avatar_view.speed, 0);
            }
            other => panic!("expected a completion, got {other:?}"),
        }
        assert!(!coord.is_teleporting());
        assert_eq!(coord.avatar_rect(), destination);
    }

    #[test]
    fn the_physical_facing_hint_overrides_overlapping_logical_x() {
        let source = rect(1_400.0, 300.0, AVATAR_SIZE.0, AVATAR_SIZE.1);
        // Logically to the left, but the caller says the destination is physically to the right.
        let destination = rect(1_300.0, 300.0, AVATAR_SIZE.0, AVATAR_SIZE.1);

        let mut coord = CompanionCoordinator::new();
        let step = coord.begin_teleport(
            1_000,
            source,
            destination,
            rect(0.0, 0.0, 1_440.0, 900.0),
            rect(1_440.0, 0.0, 1_920.0, 1_080.0),
            1,
        );
        assert_eq!(step.avatar_view.facing, 1);

        // The hold look turns toward the other display too, before the poof starts.
        let mut coord = CompanionCoordinator::new();
        let held = coord.hold_for_teleport(1_000, source, rect(0.0, 0.0, 1_440.0, 900.0), 1);
        assert_eq!(held.avatar_view.facing, 1);
    }

    #[test]
    fn snoozing_mid_teleport_does_not_replace_the_pose() {
        let mut coord = CompanionCoordinator::new();
        let source = rect(100.0, 100.0, AVATAR_SIZE.0, AVATAR_SIZE.1);
        let destination = rect(2_500.0, 300.0, AVATAR_SIZE.0, AVATAR_SIZE.1);
        coord.begin_teleport(
            1_000,
            source,
            destination,
            rect(0.0, 0.0, 1920.0, 1080.0),
            rect(1920.0, 0.0, 1920.0, 1080.0),
            1,
        );

        coord.handle_bubble_action(1_050, BubbleAction::Snooze);

        let view = coord.avatar_view();
        assert!(view.snoozed);
        assert_eq!(view.animation, "teleport-out");
        assert!(coord.is_teleporting());
    }

    #[test]
    fn cancelling_a_teleport_restores_the_idle_pose() {
        let mut coord = CompanionCoordinator::new();
        let source = rect(100.0, 100.0, AVATAR_SIZE.0, AVATAR_SIZE.1);
        let destination = rect(2_500.0, 300.0, AVATAR_SIZE.0, AVATAR_SIZE.1);

        coord.begin_teleport(
            1_000,
            source,
            destination,
            rect(0.0, 0.0, 1920.0, 1080.0),
            rect(1920.0, 0.0, 1920.0, 1080.0),
            1,
        );
        coord.cancel_teleport();
        assert!(!coord.is_teleporting());
        assert_eq!(coord.avatar_view().animation, "idle");
        assert_eq!(coord.avatar_rect(), source);
    }

    #[test]
    fn attention_epoch_and_focus_start_follow_the_working_set() {
        let mut coord = CompanionCoordinator::new();
        assert_eq!(coord.attention_epoch(), 0);
        assert_eq!(coord.attention_focus_since_ms(), None);

        coord.record_interaction(1_000, "IDE", InteractionKind::Focus);
        assert_eq!(coord.attention_epoch(), 1);
        assert_eq!(coord.attention_focus_since_ms(), Some(1_000));

        coord.record_interaction(1_500, "Browser", InteractionKind::Focus);
        assert_eq!(coord.attention_epoch(), 2);
        assert_eq!(coord.attention_focus_since_ms(), Some(1_500));

        // A click inside the same window is not a new episode.
        coord.record_interaction(1_900, "Browser", InteractionKind::Click);
        assert_eq!(coord.attention_epoch(), 2);
        assert_eq!(coord.attention_focus_since_ms(), Some(1_500));
    }
}
