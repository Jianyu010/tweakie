# Plan: Desktop Companion UI Shell & Multi-Window Attention Working Set (#206)

- Status: In progress
- Date: 2026-11-11
- Spec: [2026-11-11-desktop-companion-ui-shell.md](../specs/2026-11-11-desktop-companion-ui-shell.md)
- Tracking: [#206](https://github.com/Jianyu010/tweakie/issues/206) (Part of RFC [#198](https://github.com/Jianyu010/tweakie/issues/198))

This plan implements **Plan A** from the [Desktop Companion UI Shell spec](../specs/2026-11-11-desktop-companion-ui-shell.md)
in three ordered, independently testable slices.

---

## Slice 1: Visible Window Geometry & Model-Free `AttentionWorkingSet` Runtime (`contracts`, `driver`, `ambient-rt`)

- [ ] **1.1 Lightweight visible-window geometry in `driver` / `contracts`:**
  - Expose on-screen window geometry (`WindowFrame` / visible window descriptors with Z-order,
    `ScreenRect` or normalized display bounds, stable app ID, excluding Tweakie's own PID and
    respecting `CapturePolicy`) with graceful degradation (`Unsupported` / empty list when
    unavailable, Invariant 8).
- [ ] **1.2 `AttentionWorkingSet` in `ambient-rt`:**
  - Implement the model-free spatial + temporal attention score formula:
    $$\text{AttentionScore}(w, t) = w_{\text{focus}} + w_{\text{visible\_ratio}} + \sum_{e \in \{\text{Focus}, \text{Click}, \text{HoverScroll}, \text{CursorDwell}\}} \text{weight}(e) \cdot e^{-\lambda (t - t_e)}$$
  - Compute unoccluded visible ratios across Z-ordered windows and exponential decay over recent
    focus visits, clicks, hover-scrolls, and cursor dwell.
- [ ] **1.3 Multi-window `BehaviorEngine` & working-set `PresentationArbiter` upgrades:**
  - Upgrade `GeometrySnapshot` / `BehaviorEngine` so non-primary windows in `AttentionWorkingSet`
    act as protected viewports (preventing split-screen seam docking and choosing the union outer
    perimeter) and rapid switches inside the working set trigger **Ping-Pong Hold** hysteresis.
  - Upgrade `PresentationArbiter` to retain active `ShowHighlight`s while their target scene/window
    remains in the active working set, and defer/downgrade non-urgent `ShowBubble`s during rapid
    switching or typing flow.
- [ ] **1.4 Unit tests (`cargo test -p ambient-rt`):**
  - Side-by-side split-screen windows never dock the avatar in the seam between them.
  - High-frequency ping-pong switching between 2–3 working-set windows does not thrash avatar
    position.
  - Hover-scrolling an unfocused window promotes it into `AttentionWorkingSet`.
  - Switching focus between two co-present working-set windows preserves an active highlight on the
    reference window.

---

## Slice 2: Companion Coordinator, Non-Activating `avatar` & `highlight` Windows (`src/ui`)

- [ ] **2.1 Settings & Tray toggle (`companion_enabled`):**
  - Add `companion_enabled: bool` (default `true`) to `src/ui/src/settings.rs` with backward
    compatibility for existing `settings.json` files.
  - Add `Show Desktop Companion` check item in the system tray menu and a toggle in
    `settings.html` / `settings.js`.
- [ ] **2.2 Pure Rust companion coordinator (`src/ui/src/companion.rs`):**
  - Map `PresentationCommand`s (`AvatarMove`, `AvatarAnimate`, `ShowBubble`, `ShowHighlight`,
    `ClearHighlight`, `RaiseChatbox`, `DismissChatbox`) to window state updates.
  - Handle Retina / high-DPI logical-to-physical coordinate math, multi-monitor `work_area`
    clamping, four-way adaptive bubble placement relative to the avatar, and bounded highlight
    window rects.
- [ ] **2.3 Non-activating `avatar` and `highlight` surfaces:**
  - Create `src/ui/ui/avatar.html` & `avatar.js` (inline SVG companion + CSS state machine: `idle`,
    `moving`, `typing`, `curious`, `alert`, `nod`, `glance`).
  - Create `src/ui/ui/highlight.html` & `highlight.js` (breathing border + optional label, bounded
    to target rect, hidden when inactive for 0 GPU overhead, 100% click-through via
    `set_ignore_cursor_events(true)`).
  - Configure non-activating window styles (`NSPanel` / non-activating on macOS,
    `WS_EX_NOACTIVATE` on Windows) so typing and IME composition are never interrupted.

---

## Slice 3: On-Demand `bubble` Surface & `Raised Chatbox` Pre-UI Freeze Transition (`src/ui`)

- [ ] **3.1 On-demand `bubble` window (`src/ui/ui/bubble.html` & `bubble.js`):**
  - Render short conclusion text, optional persona badge, smooth TTL countdown bar, and three
    actions: `Dismiss`, `Snooze (5m)`, and `Expand`.
  - Enforce 5-minute snooze suppression in `companion.rs` and auto-hide on TTL expiry.
- [ ] **3.2 Pre-UI freeze capture & `Raised Chatbox` transition:**
  - Wire `companion_avatar_click` and `companion_bubble_action` in `commands.rs` / `main.rs`.
  - On `Expand` or avatar click: hide transient companion overlays first → snapshot `Recorder` and
    `capture_context` (Invariants 5 & 6) → seed `Session` and prefill/display the bubble's
    conclusion in `panel.html` / `panel.js` → raise and focus `panel`.
- [ ] **3.3 End-to-end verification:**
  - Pass `make check` and `make check-mac` with zero warnings.
