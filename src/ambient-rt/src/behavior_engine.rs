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

/// How far around the cursor point counts as "the cursor is here" when dodging.
const CURSOR_HALF: f64 = 8.0;
/// Breathing room kept between the avatar and any obstacle.
const MARGIN: f64 = 4.0;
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
#[derive(Debug, Clone, Default, PartialEq)]
pub struct GeometrySnapshot {
    /// The cursor position, `(x, y)`.
    pub cursor: (f64, f64),
    /// The focused window, when one is known.
    pub focused_window: Option<WindowFrame>,
    /// Visible text body rects (editor panes, documents, …).
    pub text_bodies: Vec<ScreenRect>,
    /// Selection/caret rects.
    pub carets: Vec<ScreenRect>,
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

    /// The avatar's current rect, including any avoidance nudge from the last cycle.
    pub fn avatar(&self) -> ScreenRect {
        self.avatar
    }

    /// The dock edge the avatar is attached to, if any.
    pub fn docked(&self) -> Option<DockEdge> {
        self.docked.as_ref().map(|(_, edge)| *edge)
    }

    /// One mechanical cycle. `now_ms` comes from the caller's clock; the return is pure data
    /// for the UI layer. Empty when nothing changed or a debounce window is still open.
    pub fn tick(&mut self, now_ms: u64, geo: &GeometrySnapshot) -> Vec<PresentationCommand> {
        let (mut target, dock) = match &geo.focused_window {
            Some(window) => {
                let edge = match &self.docked {
                    Some((app, edge)) if *app == window.app => *edge,
                    _ => self.nearest_edge(&window.rect),
                };
                (
                    dock_target(&window.rect, edge, &self.avatar),
                    Some((window.app.clone(), edge)),
                )
            }
            None => (self.avatar, None),
        };
        target = avoid(target, &obstacles(geo));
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

    fn nearest_edge(&self, window: &ScreenRect) -> DockEdge {
        let cx = self.avatar.x + self.avatar.width / 2.0;
        let cy = self.avatar.y + self.avatar.height / 2.0;
        let candidates = [
            ((cx - window.x).abs(), DockEdge::Left),
            ((cx - (window.x + window.width)).abs(), DockEdge::Right),
            ((cy - window.y).abs(), DockEdge::Top),
            ((cy - (window.y + window.height)).abs(), DockEdge::Bottom),
        ];
        candidates
            .iter()
            .min_by(|a, b| a.0.total_cmp(&b.0))
            .map(|(_, edge)| *edge)
            .expect("four candidates")
    }
}

fn obstacles(geo: &GeometrySnapshot) -> Vec<ScreenRect> {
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

/// The avatar's rect when docked to `edge`: just outside the window, riding the window's
/// extent so it follows the window as it moves.
fn dock_target(window: &ScreenRect, edge: DockEdge, avatar: &ScreenRect) -> ScreenRect {
    let (w, h) = (avatar.width, avatar.height);
    let cx = (avatar.x + w / 2.0).clamp(window.x, window.x + window.width);
    let cy = (avatar.y + h / 2.0).clamp(window.y, window.y + window.height);
    let (x, y) = match edge {
        DockEdge::Left => (window.x - w, cy - h / 2.0),
        DockEdge::Right => (window.x + window.width, cy - h / 2.0),
        DockEdge::Top => (cx - w / 2.0, window.y - h),
        DockEdge::Bottom => (cx - w / 2.0, window.y + window.height),
    };
    ScreenRect {
        x,
        y,
        width: w,
        height: h,
    }
}

/// Pushes `rect` out of every obstacle with the smallest displacement that resolves the first
/// overlap found, repeating until nothing overlaps or the pass budget is spent.
fn avoid(mut rect: ScreenRect, obstacles: &[ScreenRect]) -> ScreenRect {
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
        let (dx, dy) = pushes
            .iter()
            .min_by(|a, b| a.0.hypot(a.1).total_cmp(&b.0.hypot(b.1)))
            .copied()
            .expect("four pushes");
        rect.x += dx;
        rect.y += dy;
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
                text_bodies: vec![rect(0.0, 0.0, 300.0, 200.0)],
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
}
