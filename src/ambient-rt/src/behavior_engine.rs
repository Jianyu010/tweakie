//! BehaviorEngine (RFC #198, issue #195): the Persistence-in-the-back mechanics. It drives the
//! avatar's roaming, window-edge docking and obstacle avoidance around the cursor, text body
//! rects and selection/caret rects — everything geometric, zero thinking.
//!
//! Hard boundaries of this module: no call to `inference` or `model-call` (there is no model
//! port, by construction) and no blocking on Probe IPC — the caller feeds a [`GeometrySnapshot`]
//! (or anything implementing [`GeometrySource`]) and receives pure [`PresentationCommand`]s.
//! The engine's full cycle runs identically with no probe present. Timing is injected: `tick`
//! takes `now_ms` from the caller, so tests are deterministic.

use contracts::{AvatarMove, DockEdge, PresentationCommand, ScreenRect};
use rules::DebounceRules;

use crate::working_set::{AttentionWorkingSet, substantially_overlaps};

/// How far around the cursor point counts as "the cursor is here" when dodging.
const CURSOR_HALF: f64 = 8.0;
/// Breathing room kept between the avatar and any obstacle.
const MARGIN: f64 = 4.0;
/// Minimum displacement (in logical points) required to emit a new move when already clear of
/// obstacles on the same dock edge, suppressing sub-pixel and DPI-rounding jitter.
const POSITION_DEADZONE: f64 = 2.5;
/// How many push-out steps one avoidance pass takes, bounding the loop by construction.
const AVOID_PASSES: usize = 8;

/// A focused window as geometry plus identity: the identity keeps the dock edge sticky while
/// the same window moves.
#[derive(Debug, Clone, PartialEq)]
pub struct WindowFrame {
    pub rect: ScreenRect,
    pub app: String,
}

/// Everything the engine needs for one mechanical cycle, in screen coordinates.
#[derive(Debug, Clone, PartialEq)]
pub struct GeometrySnapshot {
    /// The cursor position, `(x, y)`.
    pub cursor: (f64, f64),
    /// The usable display bounds (the work area). The avatar is always clamped inside it, so
    /// a display-filling (maximized) window or an obstacle flush with a screen edge can never
    /// push it off-screen.
    pub display: ScreenRect,
    /// The focused window, when one is known.
    pub focused_window: Option<WindowFrame>,
    /// Visible text body rects (editor panes, documents, …).
    pub text_bodies: Vec<ScreenRect>,
    /// Selection/caret rects.
    pub carets: Vec<ScreenRect>,
    /// Secondary windows in the user's `AttentionWorkingSet` (split-screen or reference windows)
    /// whose viewports and inner seams must not be covered by the avatar.
    pub working_set_windows: Vec<ScreenRect>,
    /// Whether rapid focus switching ("ping-pong") across working-set windows is active.
    pub ping_pong_active: bool,
}

impl Default for GeometrySnapshot {
    /// A conventional primary display, so tests and partial literals stay terse.
    fn default() -> Self {
        Self {
            cursor: (0.0, 0.0),
            display: ScreenRect {
                x: 0.0,
                y: 0.0,
                width: 1920.0,
                height: 1080.0,
            },
            focused_window: None,
            text_bodies: Vec::new(),
            carets: Vec::new(),
            working_set_windows: Vec::new(),
            ping_pong_active: false,
        }
    }
}

/// Where a live source of geometry (the Probe pipeline, a test fake) hands snapshots to the
/// engine. Implementations must be cheap and non-blocking: the engine never waits on one.
pub trait GeometrySource {
    fn snapshot(&self) -> GeometrySnapshot;
}

impl GeometrySource for GeometrySnapshot {
    fn snapshot(&self) -> GeometrySnapshot {
        self.clone()
    }
}

/// Drives the avatar: docks it to the focused window's nearest edge, keeps it docked while
/// that window moves, and nudges it out of the cursor, text bodies and carets. Emits at most
/// one [`PresentationCommand::AvatarMove`] per cycle, debounced per the rules.
#[derive(Debug, Clone)]
pub struct BehaviorEngine {
    avatar: ScreenRect,
    debounce: DebounceRules,
    docked: Option<(String, DockEdge)>,
    last_emit_at_ms: Option<u64>,
    last_emit_docked: bool,
}

impl BehaviorEngine {
    /// A free-roaming avatar of `avatar_size` at `origin`, obeying `debounce` windows.
    pub fn new(origin: (f64, f64), avatar_size: (f64, f64), debounce: DebounceRules) -> Self {
        Self {
            avatar: ScreenRect {
                x: origin.0,
                y: origin.1,
                width: avatar_size.0,
                height: avatar_size.1,
            },
            debounce,
            docked: None,
            last_emit_at_ms: None,
            last_emit_docked: false,
        }
    }

    /// Replaces the debounce windows, so a settings save applies without a restart.
    pub fn set_debounce(&mut self, debounce: DebounceRules) {
        self.debounce = debounce;
    }

    /// The avatar's current rect, including any avoidance nudge from the last cycle.
    pub fn avatar(&self) -> ScreenRect {
        self.avatar
    }

    /// Teleports the avatar, for example when a hotkey summons the companion back onto a display
    /// that has replaced the one it was last on. Clears the dock so the next tick re-evaluates it.
    pub fn place_at(&mut self, rect: ScreenRect) {
        self.avatar = rect;
        self.docked = None;
        self.last_emit_at_ms = None;
        self.last_emit_docked = false;
    }

    /// The dock edge the avatar is attached to, if any.
    pub fn docked(&self) -> Option<DockEdge> {
        self.docked.as_ref().map(|(_, edge)| *edge)
    }

    /// One mechanical cycle enriched with an active [`AttentionWorkingSet`]: populates secondary
    /// working-set window obstacles and ping-pong hold state before running [`Self::tick`].
    pub fn tick_with_working_set(
        &mut self,
        now_ms: u64,
        geo: &GeometrySnapshot,
        working_set: &AttentionWorkingSet,
    ) -> Vec<PresentationCommand> {
        let mut enriched = geo.clone();
        if enriched.working_set_windows.is_empty() {
            enriched.working_set_windows = working_set.secondary_window_rects();
        }
        enriched.ping_pong_active |= working_set.is_ping_pong_active(now_ms);
        self.tick(now_ms, &enriched)
    }

    /// One mechanical cycle. `now_ms` comes from the caller's clock; the return is pure data
    /// for the UI layer. Empty when nothing changed or a debounce window is still open.
    pub fn tick(&mut self, now_ms: u64, geo: &GeometrySnapshot) -> Vec<PresentationCommand> {
        let coplanar_ws = coplanar_working_set_windows(geo);
        let obs = obstacles_with_ws(geo, &coplanar_ws);
        // Ping-Pong Hold: when the user is rapidly alternating focus between windows in the
        // AttentionWorkingSet and the avatar has already settled on a safe spot that does not
        // intrude into any co-planar working-set window or intersect any content obstacle (cursor,
        // text body, caret), hold position instead of thrashing across windows on every Cmd+Tab.
        let content_obs = content_obstacles(geo);
        if geo.ping_pong_active
            && self.docked.is_some()
            && within_display(self.avatar, &geo.display)
            && !content_obs
                .iter()
                .any(|o| intersects(expand(o, MARGIN), self.avatar))
            && !coplanar_ws.iter().any(|w| intersects(*w, self.avatar))
        {
            return Vec::new();
        }

        let (mut target, dock) = match &geo.focused_window {
            Some(window) => {
                let edge = match &self.docked {
                    Some((app, edge))
                        if *app == window.app
                            && !edge_overlaps_working_set(
                                &window.rect,
                                *edge,
                                &self.avatar,
                                &geo.display,
                                &coplanar_ws,
                            ) =>
                    {
                        *edge
                    }
                    _ => self.nearest_edge_for(&window.rect, &geo.display, &coplanar_ws),
                };
                (
                    dock_target(&window.rect, edge, &self.avatar),
                    Some((window.app.clone(), edge)),
                )
            }
            None => (self.avatar, None),
        };
        // Order matters: clamp the (possibly off-screen) dock target into the display *first*,
        // so avoidance evaluates pushes from an on-screen rect — its on-screen filter would
        // otherwise reject the correct perpendicular escape for a window flush with the display.
        // The final clamp is a no-op unless avoidance fell back to an off-screen push (an
        // obstacle spanning the whole display edge).
        target = clamp_to_display(target, &geo.display);
        if let (Some(window), Some((_, edge))) = (&geo.focused_window, &dock) {
            target = avoid_along_dock_edge(target, &window.rect, *edge, &obs, &geo.display);
        }
        target = clamp_to_display(avoid(target, &obs, &geo.display), &geo.display);
        let disp = (target.x - self.avatar.x).hypot(target.y - self.avatar.y);
        let clear_now = within_display(self.avatar, &geo.display)
            && !obs
                .iter()
                .any(|o| intersects(expand(o, MARGIN), self.avatar));
        if disp < POSITION_DEADZONE
            && clear_now
            && dock.as_ref().map(|(_, e)| *e) == self.docked.as_ref().map(|(_, e)| *e)
        {
            self.docked = dock;
            return Vec::new();
        }
        if target == self.avatar && dock == self.docked {
            return Vec::new();
        }
        let docked_now = dock.is_some();
        let quiet_ms = if docked_now {
            self.debounce.window_move_quiet_ms
        } else {
            self.debounce.mouse_move_quiet_ms
        };
        if let Some(at) = self.last_emit_at_ms
            && self.last_emit_docked == docked_now
            && now_ms.saturating_sub(at) < quiet_ms
        {
            return Vec::new();
        }
        self.avatar = target;
        self.docked = dock;
        let command = PresentationCommand::AvatarMove(AvatarMove {
            to: target,
            dock: self.docked.as_ref().map(|(_, edge)| *edge),
        });
        self.last_emit_at_ms = Some(now_ms);
        self.last_emit_docked = docked_now;
        vec![command]
    }

    fn nearest_edge_for(
        &self,
        window: &ScreenRect,
        display: &ScreenRect,
        working_set_windows: &[ScreenRect],
    ) -> DockEdge {
        let cx = self.avatar.x + self.avatar.width / 2.0;
        let cy = self.avatar.y + self.avatar.height / 2.0;
        let candidates = [
            ((cx - window.x).abs(), DockEdge::Left),
            ((cx - (window.x + window.width)).abs(), DockEdge::Right),
            ((cy - window.y).abs(), DockEdge::Top),
            ((cy - (window.y + window.height)).abs(), DockEdge::Bottom),
        ];
        // Prefer the nearest edge whose dock target does not intrude into a secondary window in
        // the user's AttentionWorkingSet (e.g. the shared inner seam of a split-screen layout).
        if !working_set_windows.is_empty()
            && let Some((_, edge)) = candidates
                .iter()
                .filter(|(_, edge)| {
                    !edge_overlaps_working_set(
                        window,
                        *edge,
                        &self.avatar,
                        display,
                        working_set_windows,
                    )
                })
                .min_by(|a, b| a.0.total_cmp(&b.0))
        {
            return *edge;
        }
        candidates
            .iter()
            .min_by(|a, b| a.0.total_cmp(&b.0))
            .map(|(_, edge)| *edge)
            .expect("four candidates")
    }
}

fn edge_overlaps_working_set(
    window: &ScreenRect,
    edge: DockEdge,
    avatar: &ScreenRect,
    display: &ScreenRect,
    working_set_windows: &[ScreenRect],
) -> bool {
    let candidate = clamp_to_display(dock_target(window, edge, avatar), display);
    working_set_windows
        .iter()
        .any(|w| intersects(expand(w, MARGIN), candidate))
}

fn coplanar_working_set_windows(geo: &GeometrySnapshot) -> Vec<ScreenRect> {
    let focused_rect = geo.focused_window.as_ref().map(|w| w.rect);
    geo.working_set_windows
        .iter()
        .copied()
        .filter(|w| focused_rect.is_none_or(|f| !substantially_overlaps(f, *w)))
        .collect()
}

fn content_obstacles(geo: &GeometrySnapshot) -> Vec<ScreenRect> {
    let mut rects = Vec::with_capacity(geo.text_bodies.len() + geo.carets.len() + 1);
    rects.push(ScreenRect {
        x: geo.cursor.0 - CURSOR_HALF,
        y: geo.cursor.1 - CURSOR_HALF,
        width: CURSOR_HALF * 2.0,
        height: CURSOR_HALF * 2.0,
    });
    rects.extend(geo.text_bodies.iter().copied());
    rects.extend(geo.carets.iter().copied());
    rects
}

fn obstacles_with_ws(geo: &GeometrySnapshot, coplanar_ws: &[ScreenRect]) -> Vec<ScreenRect> {
    let mut rects = content_obstacles(geo);
    rects.extend(coplanar_ws.iter().copied());
    rects
}

/// When docked to a window edge, prefers sliding the avatar along that docked edge to resolve
/// obstacle overlaps (such as the cursor approaching the avatar). Because a slid position remains
/// a valid riding coordinate on the same dock edge, the avatar stays where it slid to on future
/// ticks instead of snapping back when the cursor leaves.
fn avoid_along_dock_edge(
    mut rect: ScreenRect,
    window: &ScreenRect,
    edge: DockEdge,
    obstacles: &[ScreenRect],
    display: &ScreenRect,
) -> ScreenRect {
    for _ in 0..AVOID_PASSES {
        let Some(obs) = obstacles
            .iter()
            .find(|o| intersects(expand(o, MARGIN), rect))
            .copied()
        else {
            break;
        };
        let candidates: [ScreenRect; 2] = match edge {
            DockEdge::Left | DockEdge::Right => {
                let lo = window.y.max(display.y);
                let hi = (window.y + window.height - rect.height)
                    .min(display.y + display.height - rect.height)
                    .max(lo);
                let up_y = (obs.y - MARGIN - rect.height).clamp(lo, hi);
                let down_y = (obs.y + obs.height + MARGIN).clamp(lo, hi);
                [
                    ScreenRect { y: up_y, ..rect },
                    ScreenRect { y: down_y, ..rect },
                ]
            }
            DockEdge::Top | DockEdge::Bottom => {
                let lo = window.x.max(display.x);
                let hi = (window.x + window.width - rect.width)
                    .min(display.x + display.width - rect.width)
                    .max(lo);
                let left_x = (obs.x - MARGIN - rect.width).clamp(lo, hi);
                let right_x = (obs.x + obs.width + MARGIN).clamp(lo, hi);
                [
                    ScreenRect { x: left_x, ..rect },
                    ScreenRect { x: right_x, ..rect },
                ]
            }
        };
        let best = candidates
            .into_iter()
            .filter(|c| within_display(*c, display) && !intersects(expand(&obs, MARGIN), *c))
            .min_by(|a, b| {
                ((a.x - rect.x).hypot(a.y - rect.y)).total_cmp(&(b.x - rect.x).hypot(b.y - rect.y))
            });
        let Some(chosen) = best else {
            break;
        };
        rect = chosen;
    }
    rect
}

/// The avatar's rect when docked to `edge`: just outside the window, riding the window's
/// extent so it follows the window as it moves. The riding coordinate clamps the avatar's
/// edges (not its center) to the window, so it never overhangs a window smaller than the
/// avatar's reach; the display clamp in `tick` then keeps it on-screen when the window is
/// flush with the display.
fn dock_target(window: &ScreenRect, edge: DockEdge, avatar: &ScreenRect) -> ScreenRect {
    let (w, h) = (avatar.width, avatar.height);
    let cx = avatar.x + w / 2.0;
    let cy = avatar.y + h / 2.0;
    let ride_y = |cy: f64| {
        let lo = window.y;
        let hi = (window.y + window.height - h).max(lo);
        (cy - h / 2.0).clamp(lo, hi)
    };
    let ride_x = |cx: f64| {
        let lo = window.x;
        let hi = (window.x + window.width - w).max(lo);
        (cx - w / 2.0).clamp(lo, hi)
    };
    let (x, y) = match edge {
        DockEdge::Left => (window.x - w, ride_y(cy)),
        DockEdge::Right => (window.x + window.width, ride_y(cy)),
        DockEdge::Top => (ride_x(cx), window.y - h),
        DockEdge::Bottom => (ride_x(cx), window.y + window.height),
    };
    ScreenRect {
        x,
        y,
        width: w,
        height: h,
    }
}

/// Keeps the avatar fully inside the display: a dock target beside a display-filling window
/// or an avoidance push past a screen edge would otherwise leave it off-screen, and the
/// engine's state would diverge from anything a UI-side clamp could repair.
fn clamp_to_display(rect: ScreenRect, display: &ScreenRect) -> ScreenRect {
    let x_hi = (display.x + display.width - rect.width).max(display.x);
    let y_hi = (display.y + display.height - rect.height).max(display.y);
    ScreenRect {
        x: rect.x.clamp(display.x, x_hi),
        y: rect.y.clamp(display.y, y_hi),
        ..rect
    }
}

/// Pushes `rect` out of every obstacle with the smallest displacement that resolves the first
/// overlap found, repeating until nothing overlaps or the pass budget is spent. Pushes whose
/// result would leave the display are skipped while any on-screen resolution exists, so the
/// display clamp can never shove the avatar back into the obstacle it just escaped; only when
/// no push stays on-screen (an obstacle spanning the whole display edge) does the cheapest
/// push win and the clamp keep the avatar visible.
fn avoid(mut rect: ScreenRect, obstacles: &[ScreenRect], display: &ScreenRect) -> ScreenRect {
    for _ in 0..AVOID_PASSES {
        let Some(obs) = obstacles
            .iter()
            .find(|o| intersects(expand(o, MARGIN), rect))
            .copied()
        else {
            break;
        };
        let pushes = [
            (obs.x - MARGIN - (rect.x + rect.width), 0.0),
            (obs.x + obs.width + MARGIN - rect.x, 0.0),
            (0.0, obs.y - MARGIN - (rect.y + rect.height)),
            (0.0, obs.y + obs.height + MARGIN - rect.y),
        ];
        let landed = |push: &(f64, f64)| {
            let mut landed = rect;
            landed.x += push.0;
            landed.y += push.1;
            landed
        };
        let cheapest_on_screen = pushes
            .iter()
            .map(landed)
            .filter(|r| within_display(*r, display))
            .min_by(|a, b| {
                ((a.x - rect.x).hypot(a.y - rect.y)).total_cmp(&(b.x - rect.x).hypot(b.y - rect.y))
            });
        let cheapest = pushes
            .iter()
            .min_by(|a, b| a.0.hypot(a.1).total_cmp(&b.0.hypot(b.1)))
            .copied()
            .expect("four pushes");
        let chosen = cheapest_on_screen.unwrap_or_else(|| landed(&cheapest));
        rect = chosen;
    }
    rect
}

fn expand(rect: &ScreenRect, margin: f64) -> ScreenRect {
    ScreenRect {
        x: rect.x - margin,
        y: rect.y - margin,
        width: rect.width + margin * 2.0,
        height: rect.height + margin * 2.0,
    }
}

fn intersects(a: ScreenRect, b: ScreenRect) -> bool {
    a.x < b.x + b.width && b.x < a.x + a.width && a.y < b.y + b.height && b.y < a.y + a.height
}

fn within_display(rect: ScreenRect, display: &ScreenRect) -> bool {
    rect.x >= display.x
        && rect.y >= display.y
        && rect.x + rect.width <= display.x + display.width
        && rect.y + rect.height <= display.y + display.height
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: f64, y: f64, width: f64, height: f64) -> ScreenRect {
        ScreenRect {
            x,
            y,
            width,
            height,
        }
    }

    fn debounce() -> DebounceRules {
        DebounceRules {
            mouse_move_quiet_ms: 250,
            window_move_quiet_ms: 250,
            ..DebounceRules::default()
        }
    }

    fn engine_at(x: f64, y: f64) -> BehaviorEngine {
        BehaviorEngine::new((x, y), (24.0, 24.0), debounce())
    }

    fn cursor_rect(geo: &GeometrySnapshot) -> ScreenRect {
        let (cx, cy) = geo.cursor;
        rect(
            cx - CURSOR_HALF,
            cy - CURSOR_HALF,
            CURSOR_HALF * 2.0,
            CURSOR_HALF * 2.0,
        )
    }

    fn avatar_of(commands: &[PresentationCommand]) -> ScreenRect {
        commands
            .iter()
            .find_map(|c| match c {
                PresentationCommand::AvatarMove(m) => Some(m.to),
                _ => None,
            })
            .expect("an AvatarMove")
    }

    #[test]
    fn never_leaves_the_display() {
        // F1: a maximized window (its rect equals the display) must not dock the avatar
        // off-screen, and an avoidance push past a screen edge must be clamped back.
        let display = rect(0.0, 0.0, 1920.0, 1080.0);
        let mut engine = engine_at(480.0, 250.0);
        let maximized = GeometrySnapshot {
            display,
            focused_window: Some(WindowFrame {
                rect: display, // flush with the display on every side
                app: "Editor".into(),
            }),
            ..GeometrySnapshot::default()
        };
        let commands = engine.tick(1_000, &maximized);
        let m = match &commands[0] {
            PresentationCommand::AvatarMove(m) => m,
            other => panic!("expected AvatarMove, got {other:?}"),
        };
        assert!(m.dock.is_some());
        assert!(within_display(m.to, &display));
        // A text body running to the display edge can only push inward.
        let mut engine = engine_at(100.0, 500.0);
        let text = rect(0.0, 0.0, 300.0, 1080.0);
        let flush = GeometrySnapshot {
            display,
            cursor: (400.0, 540.0),
            text_bodies: vec![text],
            ..GeometrySnapshot::default()
        };
        let commands = engine.tick(2_000, &flush);
        let avatar = avatar_of(&commands);
        assert!(within_display(avatar, &display));
        assert!(!intersects(expand(&text, MARGIN), avatar));
    }

    #[test]
    fn edge_flush_obstacle_never_traps_the_avatar() {
        // F5: with a maximized window and a text body flush to the same display edge, the
        // cheapest push is off-screen and the display clamp would undo it, freezing the
        // avatar inside the obstacle. Avoidance must pick an on-screen resolution instead.
        let display = rect(0.0, 0.0, 1920.0, 1080.0);
        let text = rect(100.0, 0.0, 800.0, 600.0);
        let mut engine = engine_at(480.0, 250.0);
        let geo = GeometrySnapshot {
            display,
            focused_window: Some(WindowFrame {
                rect: display,
                app: "Editor".into(),
            }),
            text_bodies: vec![text],
            ..GeometrySnapshot::default()
        };
        let commands = engine.tick(1_000, &geo);
        let avatar = avatar_of(&commands);
        assert!(within_display(avatar, &display));
        assert!(!intersects(expand(&text, MARGIN), avatar));
        // The next tick must not "settle" back into the obstacle.
        let commands = engine.tick(2_000, &geo);
        if !commands.is_empty() {
            let avatar = avatar_of(&commands);
            assert!(within_display(avatar, &display));
            assert!(!intersects(expand(&text, MARGIN), avatar));
        }
        assert!(within_display(engine.avatar(), &display));
        assert!(!intersects(expand(&text, MARGIN), engine.avatar()));
    }

    #[test]
    fn perpendicular_escape_survives_an_edge_flush_window() {
        // F6: a bottom-docked avatar beside a full-height pane must escape horizontally. With
        // avoidance running on the unclamped dock target (y = 1080), every horizontal push is
        // filtered as off-screen and the fallback vertical push lands back inside the pane.
        let display = rect(0.0, 0.0, 1920.0, 1080.0);
        let pane = rect(400.0, 0.0, 400.0, 1080.0); // full height, flush with the display
        let mut engine = engine_at(480.0, 1_000.0); // closer to the bottom edge
        let geo = GeometrySnapshot {
            display,
            focused_window: Some(WindowFrame {
                rect: display,
                app: "Editor".into(),
            }),
            text_bodies: vec![pane],
            ..GeometrySnapshot::default()
        };
        let commands = engine.tick(1_000, &geo);
        let m = match &commands[0] {
            PresentationCommand::AvatarMove(m) => m,
            other => panic!("expected AvatarMove, got {other:?}"),
        };
        assert_eq!(m.dock, Some(DockEdge::Bottom));
        assert!(within_display(m.to, &display));
        assert!(!intersects(expand(&pane, MARGIN), m.to));
        // The escape must be horizontal, hugging the bottom edge — not a teleport upwards.
        assert!(m.to.y + m.to.height >= display.y + display.height - f64::EPSILON);
        // Stable on the next tick: no settling back into the pane.
        engine.tick(2_000, &geo);
        assert!(within_display(engine.avatar(), &display));
        assert!(!intersects(expand(&pane, MARGIN), engine.avatar()));
    }

    #[test]
    fn docks_to_the_nearest_edge() {
        let window = rect(100.0, 100.0, 400.0, 300.0);
        let mut engine = engine_at(480.0, 250.0); // closer to the right edge than any other
        let geo = GeometrySnapshot {
            focused_window: Some(WindowFrame {
                rect: window,
                app: "Editor".into(),
            }),
            ..GeometrySnapshot::default()
        };
        let commands = engine.tick(1_000, &geo);
        let m = match &commands[0] {
            PresentationCommand::AvatarMove(m) => m,
            other => panic!("expected AvatarMove, got {other:?}"),
        };
        assert_eq!(m.dock, Some(DockEdge::Right));
        assert_eq!(m.to.x, window.x + window.width);
        assert!(m.to.y >= window.y && m.to.y + m.to.height <= window.y + window.height);
    }

    #[test]
    fn stays_docked_to_the_same_edge_while_the_window_moves() {
        let mut engine = engine_at(480.0, 250.0);
        let geo = |x: f64| GeometrySnapshot {
            focused_window: Some(WindowFrame {
                rect: rect(x, 100.0, 400.0, 300.0),
                app: "Editor".into(),
            }),
            ..GeometrySnapshot::default()
        };
        engine.tick(1_000, &geo(100.0));
        // The window jumps right, past the avatar: the dock edge stays sticky.
        let commands = engine.tick(2_000, &geo(600.0));
        let m = match &commands[0] {
            PresentationCommand::AvatarMove(m) => m,
            other => panic!("expected AvatarMove, got {other:?}"),
        };
        assert_eq!(m.dock, Some(DockEdge::Right));
        assert_eq!(m.to.x, 1_000.0);
        assert!(commands.len() == 1);
    }

    #[test]
    fn keeps_the_avatar_out_of_the_cursor_rect() {
        let mut engine = engine_at(480.0, 250.0);
        let geo = GeometrySnapshot {
            cursor: (514.0, 262.0), // right where the right-docked avatar would sit
            focused_window: Some(WindowFrame {
                rect: rect(100.0, 100.0, 400.0, 300.0),
                app: "Editor".into(),
            }),
            ..GeometrySnapshot::default()
        };
        let commands = engine.tick(1_000, &geo);
        assert!(!intersects(avatar_of(&commands), cursor_rect(&geo)));
    }

    #[test]
    fn avoids_text_bodies_and_carets() {
        // The avatar starts inside the text body, so the cycle must push it clear of both.
        let mut engine = engine_at(300.0, 190.0);
        let text = rect(200.0, 150.0, 200.0, 100.0);
        let caret = rect(210.0, 160.0, 2.0, 16.0);
        let geo = GeometrySnapshot {
            text_bodies: vec![text],
            carets: vec![caret],
            ..GeometrySnapshot::default()
        };
        let commands = engine.tick(1_000, &geo);
        let avatar = avatar_of(&commands);
        // The cursor sits at (0,0)-ish from Default; only text and caret were placed.
        assert!(!intersects(expand(&text, MARGIN), avatar));
        assert!(!intersects(expand(&caret, MARGIN), avatar));
    }

    #[test]
    fn debounce_limits_mechanical_updates() {
        let mut engine = engine_at(480.0, 250.0);
        let geo = |x: f64| GeometrySnapshot {
            focused_window: Some(WindowFrame {
                rect: rect(x, 100.0, 400.0, 300.0),
                app: "Editor".into(),
            }),
            ..GeometrySnapshot::default()
        };
        assert_eq!(engine.tick(1_000, &geo(100.0)).len(), 1);
        // Inside the 250 ms window: suppressed even though the window moved.
        assert!(engine.tick(1_100, &geo(160.0)).is_empty());
        // Past the window-move quiet window: follows.
        assert_eq!(engine.tick(1_300, &geo(160.0)).len(), 1);
    }

    #[test]
    fn set_debounce_applies_a_new_window_without_a_new_engine() {
        let mut engine = engine_at(480.0, 250.0);
        let geo = |x: f64| GeometrySnapshot {
            focused_window: Some(WindowFrame {
                rect: rect(x, 100.0, 400.0, 300.0),
                app: "Editor".into(),
            }),
            ..GeometrySnapshot::default()
        };
        assert_eq!(engine.tick(1_000, &geo(100.0)).len(), 1);
        engine.set_debounce(DebounceRules {
            window_move_quiet_ms: 5_000,
            ..DebounceRules::default()
        });
        // Past the old 250 ms window, inside the new 5 s one: suppressed.
        assert!(engine.tick(1_300, &geo(160.0)).is_empty());
        assert_eq!(engine.tick(6_000, &geo(160.0)).len(), 1);
    }

    #[test]
    fn full_mechanical_cycle_runs_without_probe_or_model() {
        // Feeds only geometry snapshots — no Probe, no model port exists to call. This is the
        // invariant test: the module compiles with no probe type and the cycle completes.
        let mut engine = engine_at(50.0, 50.0);
        let frames = [
            GeometrySnapshot {
                cursor: (50.0, 50.0),
                ..GeometrySnapshot::default()
            },
            GeometrySnapshot {
                cursor: (60.0, 400.0),
                text_bodies: vec![rect(60.0, 0.0, 300.0, 200.0)],
                ..GeometrySnapshot::default()
            },
            GeometrySnapshot {
                cursor: (900.0, 600.0),
                focused_window: Some(WindowFrame {
                    rect: rect(400.0, 300.0, 500.0, 400.0),
                    app: "Browser".into(),
                }),
                carets: vec![rect(420.0, 320.0, 2.0, 16.0)],
                ..GeometrySnapshot::default()
            },
        ];
        let mut clock = 0u64;
        for frame in &frames {
            clock += 500; // past every quiet window
            for command in engine.tick(clock, frame) {
                match command {
                    PresentationCommand::AvatarMove(m) => {
                        assert!(within_display(m.to, &frame.display));
                        assert!(!intersects(cursor_rect(frame), m.to));
                        for body in &frame.text_bodies {
                            assert!(!intersects(expand(body, MARGIN), m.to));
                        }
                        for caret in &frame.carets {
                            assert!(!intersects(expand(caret, MARGIN), m.to));
                        }
                    }
                    other => panic!("mechanical cycle emitted non-move command: {other:?}"),
                }
            }
        }
    }

    #[test]
    fn split_screen_rejects_inner_seam_and_docks_to_outer_perimeter() {
        // Left window: [0..960], Right window: [960..1920].
        // Avatar starts at x=900 (closest to Left window's Right edge at x=960, which is the
        // shared inner seam overlapping the Right window). Because the Right window is in the
        // AttentionWorkingSet, the engine must reject DockEdge::Right and dock to an outer
        // perimeter edge without overlapping the Right window.
        let display = rect(0.0, 0.0, 1920.0, 1080.0);
        let left_win = rect(0.0, 40.0, 960.0, 1000.0);
        let right_win = rect(960.0, 40.0, 960.0, 1000.0);
        let mut engine = engine_at(900.0, 60.0);
        let geo = GeometrySnapshot {
            display,
            cursor: (200.0, 500.0),
            focused_window: Some(WindowFrame {
                rect: left_win,
                app: "IDE".into(),
            }),
            working_set_windows: vec![right_win],
            ..GeometrySnapshot::default()
        };
        let commands = engine.tick(1_000, &geo);
        let m = match &commands[0] {
            PresentationCommand::AvatarMove(m) => m,
            other => panic!("expected AvatarMove, got {other:?}"),
        };
        assert_ne!(
            m.dock,
            Some(DockEdge::Right),
            "must not dock to the inner split-screen seam"
        );
        assert!(
            !intersects(expand(&right_win, MARGIN), m.to),
            "avatar must not overlap secondary working-set window"
        );
    }

    #[test]
    fn ping_pong_hold_prevents_avatar_thrashing_on_rapid_focus_switches() {
        let display = rect(0.0, 0.0, 1920.0, 1080.0);
        let left_win = rect(40.0, 40.0, 880.0, 1000.0);
        let right_win = rect(960.0, 40.0, 920.0, 1000.0);
        let mut ws = AttentionWorkingSet::default();
        let mut engine = engine_at(10.0, 200.0);

        // Initial settle on Left window's outer left edge.
        let z1 = vec![
            WindowFrame {
                rect: left_win,
                app: "IDE".into(),
            },
            WindowFrame {
                rect: right_win,
                app: "Browser".into(),
            },
        ];
        ws.update(1_000, &z1, Some("IDE"), None);
        let g1 = GeometrySnapshot {
            display,
            cursor: (300.0, 300.0),
            focused_window: Some(z1[0].clone()),
            ..GeometrySnapshot::default()
        };
        assert_eq!(engine.tick_with_working_set(1_000, &g1, &ws).len(), 1);
        let settled_rect = engine.avatar();

        // Switch 1: IDE -> Browser at t=1_600, then Switch 2: Browser -> IDE at t=2_100,
        // then Switch 3: IDE -> Browser at t=2_600 (ping-pong active!).
        let z2 = vec![
            WindowFrame {
                rect: right_win,
                app: "Browser".into(),
            },
            WindowFrame {
                rect: left_win,
                app: "IDE".into(),
            },
        ];
        ws.update(1_600, &z2, Some("Browser"), None);
        ws.update(2_100, &z1, Some("IDE"), None);
        assert!(ws.is_ping_pong_active(2_100));

        // Even past the 250ms debounce window, rapid focus switching holds the avatar steady!
        let g2 = GeometrySnapshot {
            display,
            cursor: (1200.0, 300.0),
            focused_window: Some(z2[0].clone()),
            ..GeometrySnapshot::default()
        };
        ws.update(2_600, &z2, Some("Browser"), None);
        let cmds = engine.tick_with_working_set(2_600, &g2, &ws);
        assert!(
            cmds.is_empty(),
            "ping-pong hold must suppress cross-window jumping: {cmds:?}"
        );
        assert_eq!(engine.avatar(), settled_rect);
    }

    #[test]
    fn stacked_background_window_never_ejects_or_oscillates_docked_avatar() {
        // Reproduces real-world desktop stacking: a smaller focused window (800x600) floats in
        // front of a maximized background window (1920x1080). Even though the background window
        // has high unoccluded area and enters the AttentionWorkingSet, it is stacked behind the
        // focused window (not side-by-side) and must never eject or oscillate the docked avatar.
        let display = rect(0.0, 0.0, 1920.0, 1080.0);
        let front_win = rect(400.0, 200.0, 800.0, 600.0);
        let bg_maximized = rect(0.0, 0.0, 1920.0, 1080.0);
        let z_windows = vec![
            WindowFrame {
                rect: front_win,
                app: "Terminal".into(),
            },
            WindowFrame {
                rect: bg_maximized,
                app: "Browser".into(),
            },
        ];
        let mut ws = AttentionWorkingSet::default();
        ws.update(1_000, &z_windows, Some("Terminal"), Some((600.0, 400.0)));
        assert!(ws.contains_app("Browser"));
        assert!(
            ws.secondary_window_rects().is_empty(),
            "stacked background window behind focused window must not be a 2D ejector obstacle"
        );

        let mut engine = engine_at(1250.0, 450.0);
        let geo = GeometrySnapshot {
            display,
            cursor: (600.0, 400.0),
            focused_window: Some(z_windows[0].clone()),
            working_set_windows: vec![bg_maximized],
            ..GeometrySnapshot::default()
        };
        let cmds1 = engine.tick(1_000, &geo);
        assert_eq!(cmds1.len(), 1);
        let docked_pos = engine.avatar();
        assert_eq!(engine.docked(), Some(DockEdge::Right));
        assert_eq!(docked_pos.x, front_win.x + front_win.width);

        // Across subsequent ticks, the avatar stays 100% stationary with zero oscillation.
        for t in [1_500, 2_000, 2_500, 3_000] {
            let cmds = engine.tick(t, &geo);
            assert!(
                cmds.is_empty(),
                "avatar must remain completely stationary on stacked windows at t={t}: {cmds:?}"
            );
            assert_eq!(engine.avatar(), docked_pos);
        }
    }

    #[test]
    fn cursor_dodge_slides_along_docked_edge_without_snapback() {
        let display = rect(0.0, 0.0, 1920.0, 1080.0);
        let win = rect(200.0, 100.0, 800.0, 600.0);
        let mut engine = engine_at(1050.0, 350.0);

        // 1. Dock to the right edge at x = 1000.
        let g1 = GeometrySnapshot {
            display,
            cursor: (400.0, 400.0),
            focused_window: Some(WindowFrame {
                rect: win,
                app: "Editor".into(),
            }),
            ..GeometrySnapshot::default()
        };
        assert_eq!(engine.tick(1_000, &g1).len(), 1);
        let initial = engine.avatar();
        assert_eq!(initial.x, 1000.0);

        // 2. Cursor moves onto the docked avatar -> avatar slides vertically along the right edge.
        let g2 = GeometrySnapshot {
            cursor: (initial.x + 8.0, initial.y + 8.0),
            ..g1.clone()
        };
        assert_eq!(engine.tick(1_500, &g2).len(), 1);
        let slid = engine.avatar();
        assert_eq!(
            slid.x, 1000.0,
            "avatar should slide along the right edge, keeping x = 1000"
        );
        assert_ne!(slid.y, initial.y);

        // 3. Cursor leaves -> avatar stays where it slid, without snapping back!
        let cmds3 = engine.tick(2_000, &g1);
        assert!(
            cmds3.is_empty(),
            "avatar must stay at its slid edge position without snapping back: {cmds3:?}"
        );
        assert_eq!(engine.avatar(), slid);
    }
}
