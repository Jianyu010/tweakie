//! Model-Free Multi-Window Attention Working Set (`AttentionWorkingSet`, RFC #198 / issue #206).
//!
//! Computes the set of windows currently holding the user's visual or interactive attention
//! without calling any model. Combines:
//! 1. Current OS focus (`w_focus`),
//! 2. Spatial co-presence via exact Z-order unoccluded visible area ratio (`w_visible_ratio`),
//! 3. Exponentially decaying interaction heat over `Focus`, `Click`, `HoverScroll`, and
//!    `CursorDwell` events:
//!
//! $$\text{AttentionScore}(w, t) = w_{\text{focus}} + w_{\text{visible\_ratio}} + \sum_{e} \text{weight}(e) \cdot e^{-\lambda (t - t_e)}$$

use contracts::{ScreenRect, TargetVersion, WorkspaceInfo};

use crate::behavior_engine::WindowFrame;

/// How many recent foreground switches the attention view exposes for diagnosis.
pub const MAX_SWITCH_CHAIN: usize = 8;

/// Interaction events that contribute to a window's temporal attention heat.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InteractionKind {
    /// Window received keyboard/active focus.
    Focus,
    /// Mouse click inside the window.
    Click,
    /// Trackpad or wheel scroll over the window (including unfocused hover-scroll).
    HoverScroll,
    /// Pointer dwelling inside the window's unoccluded bounds.
    CursorDwell,
}

/// Parameters governing [`AttentionWorkingSet`] scoring and ping-pong hysteresis.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WorkingSetConfig {
    /// Base score added when a window currently holds OS focus.
    pub focus_weight: f64,
    /// Maximum score added for a 100% unoccluded visible window (`visible_ratio * visible_ratio_weight`).
    pub visible_ratio_weight: f64,
    /// Weight of a `Focus` transition event at $\Delta t = 0$.
    pub event_focus_weight: f64,
    /// Weight of a `Click` event at $\Delta t = 0$.
    pub event_click_weight: f64,
    /// Weight of a `HoverScroll` event at $\Delta t = 0$.
    pub event_hover_scroll_weight: f64,
    /// Weight of a `CursorDwell` sample at $\Delta t = 0$.
    pub event_cursor_dwell_weight: f64,
    /// Exponential decay rate $\lambda$ per millisecond (default `0.0001`, i.e. $\tau = 10\,\text{s}$).
    pub decay_lambda_per_ms: f64,
    /// Minimum `AttentionScore(w, t)` required for a window to belong to the active working set.
    pub threshold: f64,
    /// Sliding window (ms) for detecting rapid multi-window focus ping-pong.
    pub ping_pong_window_ms: u64,
    /// Minimum focus switches within `ping_pong_window_ms` to enter Ping-Pong Hold.
    pub ping_pong_min_switches: usize,
    /// Maximum age (ms) to retain interaction events before pruning.
    pub max_event_age_ms: u64,
}

impl Default for WorkingSetConfig {
    fn default() -> Self {
        Self {
            focus_weight: 1.0,
            visible_ratio_weight: 0.75,
            event_focus_weight: 0.60,
            event_click_weight: 0.50,
            event_hover_scroll_weight: 0.55,
            event_cursor_dwell_weight: 0.35,
            decay_lambda_per_ms: 0.0001,
            threshold: 0.30,
            ping_pong_window_ms: 5_000,
            ping_pong_min_switches: 2,
            max_event_age_ms: 30_000,
        }
    }
}

impl WorkingSetConfig {
    fn event_weight(&self, kind: InteractionKind) -> f64 {
        match kind {
            InteractionKind::Focus => self.event_focus_weight,
            InteractionKind::Click => self.event_click_weight,
            InteractionKind::HoverScroll => self.event_hover_scroll_weight,
            InteractionKind::CursorDwell => self.event_cursor_dwell_weight,
        }
    }
}

/// One window evaluated by [`AttentionWorkingSet`], with its geometry, unoccluded ratio, and score.
#[derive(Debug, Clone, PartialEq)]
pub struct WorkingWindow {
    pub app: String,
    pub rect: ScreenRect,
    pub focused: bool,
    pub unoccluded_ratio: f64,
    pub score: f64,
}

#[derive(Debug, Clone)]
struct RecordedInteraction {
    at_ms: u64,
    app: String,
    kind: InteractionKind,
}

/// What the caller already knows and the view folds in. The working set never reads these
/// itself: a workspace adapter supplies the metadata, the driver the idle time.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AttentionInputs {
    /// How long the user has been idle, in milliseconds.
    pub idle_ms: u64,
    /// The focused workspace's metadata, when a document channel could report it.
    pub workspace: Option<WorkspaceInfo>,
    /// The target slice's version, when a bounded read issued one.
    pub target_version: Option<TargetVersion>,
    /// Capture pause, Secure Input or the lock screen.
    pub paused: bool,
    pub locked: bool,
}

/// One read-only view of what holds the user's attention: the working set's own history (epoch,
/// focus start, ping-pong, switch chain) combined with the caller's metadata. Nothing in it is
/// body text, and nothing in it is a second attention model.
#[derive(Debug, Clone, PartialEq)]
pub struct AttentionView {
    /// Advances on every foreground focus change; a pending look from an older epoch is void.
    pub epoch: u64,
    /// The app holding focus, when one is known.
    pub current: Option<String>,
    /// When the current focus episode began, in the caller's clock.
    pub focus_since_ms: Option<u64>,
    pub idle_ms: u64,
    pub ping_pong_active: bool,
    /// Recent focus switches, oldest first, at most [`MAX_SWITCH_CHAIN`].
    pub switch_chain: Vec<(u64, String)>,
    /// The focused workspace's metadata, including its selection and conservative `secure` flag.
    pub workspace: Option<WorkspaceInfo>,
    pub target_version: Option<TargetVersion>,
    pub paused: bool,
    pub locked: bool,
}

/// Tracks the user's multi-window `AttentionWorkingSet` over time using pure geometry and
/// interaction timestamps.
#[derive(Debug, Clone)]
pub struct AttentionWorkingSet {
    config: WorkingSetConfig,
    events: Vec<RecordedInteraction>,
    focus_switches: Vec<(u64, String)>,
    last_focused_app: Option<String>,
    last_dwell_sample: Option<(u64, String)>,
    active_windows: Vec<WorkingWindow>,
    /// The current focus episode; every change advances it.
    epoch: u64,
    focus_since_ms: Option<u64>,
}

impl Default for AttentionWorkingSet {
    fn default() -> Self {
        Self::new(WorkingSetConfig::default())
    }
}

impl AttentionWorkingSet {
    pub fn new(config: WorkingSetConfig) -> Self {
        Self {
            config,
            events: Vec::new(),
            focus_switches: Vec::new(),
            last_focused_app: None,
            last_dwell_sample: None,
            active_windows: Vec::new(),
            epoch: 0,
            focus_since_ms: None,
        }
    }

    pub fn config(&self) -> &WorkingSetConfig {
        &self.config
    }

    /// The current focus episode; a look made under one epoch is void after a switch.
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// When the current focus episode began, in the caller's clock.
    pub fn focus_since_ms(&self) -> Option<u64> {
        self.focus_since_ms
    }

    /// One read-only attention view at `now_ms`, folding in what the caller already knows.
    pub fn view(&self, now_ms: u64, inputs: AttentionInputs) -> AttentionView {
        let start = self.focus_switches.len().saturating_sub(MAX_SWITCH_CHAIN);
        AttentionView {
            epoch: self.epoch,
            current: self.last_focused_app.clone(),
            focus_since_ms: self.focus_since_ms,
            idle_ms: inputs.idle_ms,
            ping_pong_active: self.is_ping_pong_active(now_ms),
            switch_chain: self.focus_switches[start..].to_vec(),
            workspace: inputs.workspace,
            target_version: inputs.target_version,
            paused: inputs.paused,
            locked: inputs.locked,
        }
    }

    /// Records an explicit interaction event (`Focus`, `Click`, `HoverScroll`, `CursorDwell`)
    /// attributed to `app` at `now_ms`.
    pub fn record_event(&mut self, now_ms: u64, app: impl Into<String>, kind: InteractionKind) {
        let app = app.into();
        if app.is_empty() {
            return;
        }
        if kind == InteractionKind::Focus && self.last_focused_app.as_deref() != Some(app.as_str())
        {
            if self.last_focused_app.is_some() {
                self.focus_switches.push((now_ms, app.clone()));
            }
            self.note_focus(now_ms, app.clone());
        }
        self.events.push(RecordedInteraction {
            at_ms: now_ms,
            app,
            kind,
        });
        self.prune(now_ms);
    }

    /// Evaluates a front-to-back Z-ordered list of visible windows at `now_ms`, updating
    /// focus transitions, cursor dwell, unoccluded visible ratios, and `AttentionScore(w, t)`.
    ///
    /// The first window in `z_ordered` that matches `focused_app` (or index 0 when `focused_app`
    /// is `Some`) is treated as the focused window.
    pub fn update(
        &mut self,
        now_ms: u64,
        z_ordered: &[WindowFrame],
        focused_app: Option<&str>,
        cursor: Option<(f64, f64)>,
    ) -> &[WorkingWindow] {
        self.prune(now_ms);

        let effective_focus = focused_app
            .filter(|f| !f.is_empty() && z_ordered.iter().any(|w| w.app == *f))
            .or_else(|| {
                z_ordered
                    .first()
                    .map(|w| w.app.as_str())
                    .filter(|s| !s.is_empty())
            });

        if let Some(focused) = effective_focus
            && self.last_focused_app.as_deref() != Some(focused)
        {
            if self.last_focused_app.is_some() {
                self.focus_switches.push((now_ms, focused.to_string()));
            }
            self.note_focus(now_ms, focused.to_string());
            self.events.push(RecordedInteraction {
                at_ms: now_ms,
                app: focused.to_string(),
                kind: InteractionKind::Focus,
            });
        }

        // Attribute cursor dwell to the topmost window under the pointer, throttled to at most
        // one sample per 500 ms per window so high-frequency ticks do not inflate the sum.
        if let Some((cx, cy)) = cursor
            && let Some(top_under_cursor) = z_ordered
                .iter()
                .find(|w| !w.app.is_empty() && contains_point(&w.rect, cx, cy))
        {
            let should_sample = !matches!(
                &self.last_dwell_sample,
                Some((last_at, last_app))
                    if *last_app == top_under_cursor.app && now_ms.saturating_sub(*last_at) < 500
            );
            if should_sample {
                self.last_dwell_sample = Some((now_ms, top_under_cursor.app.clone()));
                self.events.push(RecordedInteraction {
                    at_ms: now_ms,
                    app: top_under_cursor.app.clone(),
                    kind: InteractionKind::CursorDwell,
                });
            }
        }

        let mut active = Vec::new();
        let mut focused_assigned = false;

        for (idx, win) in z_ordered.iter().enumerate() {
            let total_area = area(&win.rect);
            if total_area <= 0.0 {
                continue;
            }
            let occluders: Vec<ScreenRect> = z_ordered[..idx].iter().map(|w| w.rect).collect();
            let unoccluded_ratio = unoccluded_area(win.rect, &occluders) / total_area;
            let is_focused = !focused_assigned && effective_focus.is_some_and(|f| f == win.app);
            if is_focused {
                focused_assigned = true;
            }
            let score = self.score_for(now_ms, &win.app, is_focused, unoccluded_ratio);
            if score >= self.config.threshold {
                active.push(WorkingWindow {
                    app: win.app.clone(),
                    rect: win.rect,
                    focused: is_focused,
                    unoccluded_ratio,
                    score,
                });
            }
        }

        self.active_windows = active;
        &self.active_windows
    }

    /// Computes $\text{AttentionScore}(w, t)$ for a window at `now_ms`.
    pub fn score_for(
        &self,
        now_ms: u64,
        app: &str,
        is_focused: bool,
        unoccluded_ratio: f64,
    ) -> f64 {
        let w_focus = if is_focused {
            self.config.focus_weight
        } else {
            0.0
        };
        let w_visible = unoccluded_ratio.clamp(0.0, 1.0) * self.config.visible_ratio_weight;
        let event_sum: f64 = if app.is_empty() {
            0.0
        } else {
            self.events
                .iter()
                .filter(|e| e.app == app && now_ms >= e.at_ms)
                .map(|e| {
                    let dt = (now_ms - e.at_ms) as f64;
                    self.config.event_weight(e.kind) * (-self.config.decay_lambda_per_ms * dt).exp()
                })
                .sum()
        };
        w_focus + w_visible + event_sum
    }

    /// Windows currently in the active `AttentionWorkingSet` ($\text{AttentionScore} \ge \theta$).
    pub fn active_windows(&self) -> &[WorkingWindow] {
        &self.active_windows
    }

    /// Whether `app` is currently a member of the active `AttentionWorkingSet`.
    pub fn contains_app(&self, app: &str) -> bool {
        !app.is_empty() && self.active_windows.iter().any(|w| w.app == app)
    }

    /// Secondary (non-focused) windows in the active working set that are co-planar /
    /// side-by-side with the focused window (not stacked behind it), whose viewports must be
    /// protected as obstacles so the avatar never docks on an inner split-screen seam or covers
    /// a side-by-side reference window.
    pub fn secondary_window_rects(&self) -> Vec<ScreenRect> {
        let focused_rect = self
            .active_windows
            .iter()
            .find(|w| w.focused)
            .map(|w| w.rect);
        self.active_windows
            .iter()
            .filter(|w| !w.focused)
            .filter(|w| focused_rect.is_none_or(|f| !substantially_overlaps(f, w.rect)))
            .map(|w| w.rect)
            .collect()
    }

    /// Union bounding box of all windows in the active working set, when non-empty.
    pub fn union_bounds(&self) -> Option<ScreenRect> {
        let first = self.active_windows.first()?;
        let mut left = first.rect.x;
        let mut top = first.rect.y;
        let mut right = first.rect.x + first.rect.width;
        let mut bottom = first.rect.y + first.rect.height;
        for w in &self.active_windows[1..] {
            left = left.min(w.rect.x);
            top = top.min(w.rect.y);
            right = right.max(w.rect.x + w.rect.width);
            bottom = bottom.max(w.rect.y + w.rect.height);
        }
        Some(ScreenRect {
            x: left,
            y: top,
            width: (right - left).max(0.0),
            height: (bottom - top).max(0.0),
        })
    }

    /// Whether the user is rapidly switching focus ("ping-ponging") between windows in the
    /// active `AttentionWorkingSet` within `ping_pong_window_ms`.
    pub fn is_ping_pong_active(&self, now_ms: u64) -> bool {
        let cutoff = now_ms.saturating_sub(self.config.ping_pong_window_ms);
        let recent: Vec<&str> = self
            .focus_switches
            .iter()
            .filter(|(at, app)| *at >= cutoff && self.contains_app(app))
            .map(|(_, app)| app.as_str())
            .collect();
        recent.len() >= self.config.ping_pong_min_switches
    }

    /// Starts a new focus episode: the epoch advances and the start time resets. Every new
    /// app, including the first, opens one.
    fn note_focus(&mut self, now_ms: u64, app: String) {
        self.epoch = self.epoch.saturating_add(1);
        self.focus_since_ms = Some(now_ms);
        self.last_focused_app = Some(app);
    }

    fn prune(&mut self, now_ms: u64) {
        let event_cutoff = now_ms.saturating_sub(self.config.max_event_age_ms);
        self.events.retain(|e| e.at_ms >= event_cutoff);
        let switch_cutoff = now_ms.saturating_sub(self.config.ping_pong_window_ms);
        self.focus_switches.retain(|(at, _)| *at >= switch_cutoff);
    }
}

fn area(r: &ScreenRect) -> f64 {
    r.width.max(0.0) * r.height.max(0.0)
}

fn contains_point(r: &ScreenRect, x: f64, y: f64) -> bool {
    x >= r.x && x <= r.x + r.width && y >= r.y && y <= r.y + r.height
}

pub(crate) fn substantially_overlaps(a: ScreenRect, b: ScreenRect) -> bool {
    let Some(inter) = intersection(a, b) else {
        return false;
    };
    let min_area = area(&a).min(area(&b));
    min_area > 0.0 && area(&inter) / min_area > 0.05
}

fn intersection(a: ScreenRect, b: ScreenRect) -> Option<ScreenRect> {
    let x1 = a.x.max(b.x);
    let y1 = a.y.max(b.y);
    let x2 = (a.x + a.width).min(b.x + b.width);
    let y2 = (a.y + a.height).min(b.y + b.height);
    if x2 > x1 && y2 > y1 {
        Some(ScreenRect {
            x: x1,
            y: y1,
            width: x2 - x1,
            height: y2 - y1,
        })
    } else {
        None
    }
}

/// Computes the exact unoccluded area of `target` after subtracting `occluders` above it in Z-order.
pub fn unoccluded_area(target: ScreenRect, occluders: &[ScreenRect]) -> f64 {
    let mut fragments = vec![target];
    for &occ in occluders {
        let mut next = Vec::new();
        for frag in fragments {
            let Some(inter) = intersection(frag, occ) else {
                next.push(frag);
                continue;
            };
            // Top strip above `inter`
            if inter.y > frag.y {
                next.push(ScreenRect {
                    x: frag.x,
                    y: frag.y,
                    width: frag.width,
                    height: inter.y - frag.y,
                });
            }
            // Bottom strip below `inter`
            let frag_bottom = frag.y + frag.height;
            let inter_bottom = inter.y + inter.height;
            if frag_bottom > inter_bottom {
                next.push(ScreenRect {
                    x: frag.x,
                    y: inter_bottom,
                    width: frag.width,
                    height: frag_bottom - inter_bottom,
                });
            }
            // Left strip beside `inter`
            if inter.x > frag.x {
                next.push(ScreenRect {
                    x: frag.x,
                    y: inter.y,
                    width: inter.x - frag.x,
                    height: inter.height,
                });
            }
            // Right strip beside `inter`
            let frag_right = frag.x + frag.width;
            let inter_right = inter.x + inter.width;
            if frag_right > inter_right {
                next.push(ScreenRect {
                    x: inter_right,
                    y: inter.y,
                    width: frag_right - inter_right,
                    height: inter.height,
                });
            }
        }
        fragments = next;
        if fragments.is_empty() {
            return 0.0;
        }
    }
    fragments.iter().map(area).sum()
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

    #[test]
    fn split_screen_co_visible_windows_both_enter_working_set() {
        let mut ws = AttentionWorkingSet::default();
        let windows = vec![
            WindowFrame {
                rect: rect(0.0, 0.0, 960.0, 1080.0),
                app: "IDE".into(),
            },
            WindowFrame {
                rect: rect(960.0, 0.0, 960.0, 1080.0),
                app: "Browser".into(),
            },
        ];
        let active = ws.update(1_000, &windows, Some("IDE"), Some((400.0, 500.0)));
        assert_eq!(
            active.len(),
            2,
            "both split-screen windows must be in working set"
        );
        assert!(ws.contains_app("IDE"));
        assert!(ws.contains_app("Browser"));
        assert_eq!(
            ws.secondary_window_rects(),
            vec![rect(960.0, 0.0, 960.0, 1080.0)]
        );
    }

    #[test]
    fn fully_occluded_background_window_without_recent_events_is_excluded() {
        let mut ws = AttentionWorkingSet::default();
        let windows = vec![
            WindowFrame {
                rect: rect(0.0, 0.0, 1920.0, 1080.0),
                app: "MaximizedIDE".into(),
            },
            WindowFrame {
                rect: rect(200.0, 200.0, 800.0, 600.0),
                app: "HiddenBehind".into(),
            },
        ];
        let active = ws.update(1_000, &windows, Some("MaximizedIDE"), None);
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].app, "MaximizedIDE");
        assert!(!ws.contains_app("HiddenBehind"));
    }

    #[test]
    fn unfocused_hover_scroll_promotes_partially_occluded_window_into_working_set() {
        let mut ws = AttentionWorkingSet::default();
        // Reference window is 80% covered by the front window (unoccluded ratio = 0.20, which on
        // its own gives 0.20 * 0.75 = 0.15 < 0.30 threshold).
        let windows = vec![
            WindowFrame {
                rect: rect(0.0, 0.0, 800.0, 1000.0),
                app: "Editor".into(),
            },
            WindowFrame {
                rect: rect(0.0, 0.0, 1000.0, 1000.0),
                app: "Docs".into(),
            },
        ];
        ws.update(1_000, &windows, Some("Editor"), None);
        assert!(!ws.contains_app("Docs"));

        // User hover-scrolls the visible strip of Docs without changing focus.
        ws.record_event(1_100, "Docs", InteractionKind::HoverScroll);
        ws.update(1_100, &windows, Some("Editor"), None);
        assert!(
            ws.contains_app("Docs"),
            "hover-scroll must promote unfocused reference window into working set"
        );
    }

    #[test]
    fn rapid_focus_alternation_triggers_ping_pong_hysteresis() {
        let mut ws = AttentionWorkingSet::default();
        let windows = vec![
            WindowFrame {
                rect: rect(0.0, 0.0, 960.0, 1080.0),
                app: "A".into(),
            },
            WindowFrame {
                rect: rect(960.0, 0.0, 960.0, 1080.0),
                app: "B".into(),
            },
        ];
        ws.update(1_000, &windows, Some("A"), None);
        assert!(!ws.is_ping_pong_active(1_000));
        ws.update(1_800, &windows, Some("B"), None);
        assert!(!ws.is_ping_pong_active(1_800));
        ws.update(2_400, &windows, Some("A"), None);
        assert!(
            ws.is_ping_pong_active(2_400),
            "two rapid switches between active working-set windows must activate ping-pong hold"
        );
        // After the 5s ping-pong window elapses without switches, ping-pong hold clears.
        ws.update(8_000, &windows, Some("A"), None);
        assert!(!ws.is_ping_pong_active(8_000));
    }

    fn two_windows() -> Vec<WindowFrame> {
        vec![
            WindowFrame {
                rect: rect(0.0, 0.0, 960.0, 1080.0),
                app: "A".into(),
            },
            WindowFrame {
                rect: rect(960.0, 0.0, 960.0, 1080.0),
                app: "B".into(),
            },
        ]
    }

    #[test]
    fn the_attention_view_advances_its_epoch_on_each_focus_episode() {
        let windows = two_windows();
        let mut ws = AttentionWorkingSet::default();
        let view = ws.view(0, AttentionInputs::default());
        assert_eq!(view.epoch, 0, "no focus has been observed yet");
        assert!(view.current.is_none() && view.focus_since_ms.is_none());

        ws.update(1_000, &windows, Some("A"), None);
        let view = ws.view(1_000, AttentionInputs::default());
        assert_eq!(view.epoch, 1);
        assert_eq!(view.current.as_deref(), Some("A"));
        assert_eq!(view.focus_since_ms, Some(1_000));
        assert!(view.switch_chain.is_empty(), "the first focus is no switch");

        ws.update(1_600, &windows, Some("B"), None);
        ws.update(2_200, &windows, Some("A"), None);
        let view = ws.view(2_200, AttentionInputs::default());
        assert_eq!(view.epoch, 3);
        assert_eq!(view.current.as_deref(), Some("A"));
        assert_eq!(view.focus_since_ms, Some(2_200));
        assert_eq!(
            view.switch_chain,
            vec![(1_600, "B".to_string()), (2_200, "A".to_string())]
        );
        assert!(view.ping_pong_active, "two rapid switches is ping-pong");
    }

    #[test]
    fn the_switch_chain_stays_bounded() {
        let windows = two_windows();
        let mut ws = AttentionWorkingSet::default();
        let mut now = 0;
        for i in 0..12 {
            now += 100;
            let app = if i % 2 == 0 { "A" } else { "B" };
            ws.update(now, &windows, Some(app), None);
        }
        let view = ws.view(now, AttentionInputs::default());
        assert_eq!(view.epoch, 12);
        assert_eq!(view.switch_chain.len(), MAX_SWITCH_CHAIN);
        assert_eq!(
            view.switch_chain.last().map(|(_, app)| app.as_str()),
            Some("B"),
            "the newest switch is kept"
        );
    }

    #[test]
    fn the_view_carries_the_callers_metadata_unchanged() {
        use contracts::{
            ContentAction, ContentKind, ContentSource, DocumentId, TargetAnchor, TargetHash,
            WorkspaceId, WorkspaceSelection,
        };
        let info = WorkspaceInfo {
            workspace_id: WorkspaceId("word".into()),
            document_id: DocumentId("C:/docs/report.docx".into()),
            kind: ContentKind::Document,
            label: Some("report.docx".into()),
            dirty: Some(true),
            secure: false,
            selection: Some(WorkspaceSelection {
                start: 120,
                end: 125,
                caret: 125,
            }),
            location: None,
            selection_address: None,
            used_region: None,
            actions: vec![ContentAction::Read],
            source: ContentSource::Com,
        };
        let version = TargetVersion {
            workspace_id: WorkspaceId("word".into()),
            document_id: DocumentId("C:/docs/report.docx".into()),
            target_anchor: TargetAnchor("text_range:120".into()),
            target_hash: TargetHash("sha1:raw".into()),
        };
        let ws = AttentionWorkingSet::default();
        let view = ws.view(
            55,
            AttentionInputs {
                idle_ms: 5_400,
                workspace: Some(info.clone()),
                target_version: Some(version.clone()),
                paused: true,
                locked: false,
            },
        );
        assert_eq!(view.idle_ms, 5_400);
        assert_eq!(view.workspace, Some(info));
        assert_eq!(view.target_version, Some(version));
        assert!(view.paused && !view.locked);
    }
}
