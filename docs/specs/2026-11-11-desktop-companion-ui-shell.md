# Desktop Companion UI Shell & Model-Free Multi-Window Attention Runtime

- Status: Implemented (issue [#206](https://github.com/Jianyu010/tweakie/issues/206), RFC [#198](https://github.com/Jianyu010/tweakie/issues/198); cat-anchored chatbox and Windows geometry in [#280](https://github.com/Jianyu010/tweakie/issues/280))
- Date: 2026-11-11
- Plan: [2026-11-11-desktop-companion-ui-shell.md](../plans/2026-11-11-desktop-companion-ui-shell.md)
- Related: [2026-10-22-layered-architecture.md](2026-10-22-layered-architecture.md), [invariants-and-privacy.md](../protocols/invariants-and-privacy.md)

This specification defines the architecture, mathematical model, and boundary contracts for
**Stream 2: Desktop Companion UI Shell** (`Avatar`, `Bubble`, `Read-Only Highlight Overlay`, and
`Raised Chatbox`) together with the **model-free multi-window attention runtime** in `ambient-rt`
that guarantees zero focus stealing across both OS input focus and human visual attention.

---

## 1. Problem Statement: Dual Focus Preservation

"Never stealing focus" on a desktop companion has two distinct dimensions:

1. **OS Input Focus & Z-Order Preservation (Mechanical):**
   Showing, moving, or interacting with ambient surfaces (`avatar`, `bubble`, `highlight`) must
   never steal keyboard focus (`keyWindow` / `foregroundWindow`), interrupt an active IME
   composition window, or alter the Z-order stacking of the user's open windows.
2. **Visual & Cognitive Attention Preservation (Multi-Window Working Set):**
   User attention is rarely confined to the single topmost OS window (`focused_window`). In daily
   workflows, attention spans:
   - **Parallel / Split-Screen Windows (Spatial Co-presence):** Side-by-side windows (e.g., a
     reference PDF or video on the left and an active IDE on the right) or hover-scrolling an
     unfocused window while typing in another.
   - **High-Frequency Switching Sets (Temporal Ping-Pong):** Rapidly cycling across 2–4 windows
     (`IDE` ↔ `Terminal` ↔ `Browser`) to compare outputs.

If `BehaviorEngine` and `PresentationArbiter` only inspect the single topmost `focused_window`:
- Docking to the left edge of a right-half IDE wedges the avatar and bubble directly over the center
  of the left-half reference window;
- Rapid `Cmd+Tab` / `Alt+Tab` switching causes the avatar to leap back and forth across the screen
  (peripheral motion is the strongest visual attention hijacker);
- Switching keyboard focus from a reference window to an editor immediately wipes an active
  `ShowHighlight` on the reference window (`scene_changed`).

---

## 2. Architecture & Data Flow Diagrams

### 2.1 End-to-End Architecture & Data Flow

```mermaid
flowchart TD
    subgraph L1["L1 Foundation: driver (macOS / Windows)"]
        Cursor["OsDriver::cursor()"]
        VisWin["OsDriver::visible_windows() (Z-order, ScreenRect, App ID, policy-filtered)"]
        InputTap["OsDriver::watch_input() (Click, Scroll / HoverScroll)"]
    end

    subgraph L2["L2 Capabilities: recorder"]
        EventTrack["Rolling Event Track (FocusChanged, Click, Scroll, SelectionChanged)"]
    end

    subgraph L4["L4 Runtime: ambient-rt (Model-Free Persistence Runtime)"]
        AWS["AttentionWorkingSet: AttentionScore(w, t) Spatial + Temporal Decay"]
        BE["BehaviorEngine: Union Outer-Perimeter Docking + Viewport Avoidance + Ping-Pong Hysteresis"]
        PA["PresentationArbiter: Working-Set Highlight Retention + Flow-State Bubble Deferral"]
    end

    subgraph L5["L5 UI Shell: src/ui (Three Non-Activating Surfaces + Raised Chatbox)"]
        Disp["Companion Coordinator & Locomotion Controller (companion.rs)"]
        W_Avatar["WebviewWindow: avatar (72x72, Non-Activating, 60fps 2.5D/Live2D Rigged Cat)"]
        W_Bubble["WebviewWindow: bubble (280x120 On-Demand, TTL Bar, Dismiss / Snooze 5m / Expand)"]
        W_Highlight["WebviewWindow: highlight (On-Demand Bounded Rect, 100% Click-Through)"]
        W_Panel["WebviewWindow: panel (Raised Chatbox, Pre-UI Freeze Capture)"]
    end

    Cursor --> AWS
    VisWin --> AWS
    InputTap --> EventTrack
    EventTrack --> AWS

    AWS -->|"WorkingSet (Protected Viewports, Primary/Union Target, Ping-Pong Lock)"| BE
    AWS -->|"Active Working-Set Scenes + Cognitive Flow State"| PA

    BE -->|"PresentationCommand::AvatarMove"| Disp
    PA -->|"PresentationCommand::AvatarAnimate"| Disp
    PA -->|"PresentationCommand::ShowBubble"| Disp
    PA -->|"PresentationCommand::{ShowHighlight, ClearHighlight}"| Disp
    PA -->|"PresentationCommand::{RaiseChatbox, DismissChatbox}"| Disp

    Disp -->|"set_position + avatar-state"| W_Avatar
    Disp -->|"position near avatar + bubble-state"| W_Bubble
    Disp -->|"bounded rect + set_ignore_cursor_events(true)"| W_Highlight
    Disp -->|"pre-UI snapshot + panel-opened (with bubble context)"| W_Panel

    W_Bubble -->|"companion_bubble_action (dismiss | snooze | expand)"| Disp
    W_Avatar -->|"companion_avatar_click"| Disp
```

### 2.2 Multi-Window Split-Screen Avoidance & Ping-Pong Hysteresis

```mermaid
flowchart LR
    subgraph Bad["Naive Single-Window Docking (Broken in Split-Screen)"]
        direction LR
        L1_Win["Left Window: Reference PDF (Unfocused, Watched)"]
        Seam["❌ Avatar/Bubble docks to Right Window's Left Edge (Covers PDF!)"]
        R1_Win["Right Window: IDE (Focused)"]
        L1_Win --- Seam --- R1_Win
    end

    subgraph Good["Working-Set Union Outer-Perimeter Docking (Plan A)"]
        direction LR
        L2_Win["Left Window: PDF (In WorkingSet → Protected Viewport)"]
        R2_Win["Right Window: IDE (In WorkingSet → Protected Viewport)"]
        Outer["✅ Avatar docks to Union Outer Perimeter / Safe Corner (Zero Occlusion)"]
        L2_Win --- R2_Win --- Outer
    end
```

### 2.3 Bubble / Avatar → Raised Chatbox Pre-UI Capture Sequence

```mermaid
sequenceDiagram
    autonumber
    actor User
    participant Bubble as WebviewWindow (bubble / avatar)
    participant UI as src/ui Coordinator
    participant Rec as L2 Recorder & L2 Protocols
    participant Arb as L4 PresentationArbiter
    participant Panel as WebviewWindow (panel / RaisedChatbox)

    User->>Bubble: Click "Expand" on Bubble (or click Avatar)
    Bubble->>UI: invoke("companion_bubble_action", { action: "expand" })
    Note over UI,Bubble: Invariant 5 & 6: Hide transient bubble/highlight before capture
    UI->>Bubble: bubble.hide() & highlight.hide()
    UI->>Rec: recorder.snapshot(ATTENTION_WINDOW) + capture_context(driver)
    Rec-->>UI: Frozen AttentionClip + ContextPacket (User's original scene)
    UI->>UI: Session::reset_with_clip(context, clip) + attach Bubble conclusion/prefill
    UI->>Arb: submit(now_ms, result, Some(OutputGrade::RaisedChatbox))
    Arb-->>UI: PresentationCommand::RaiseChatbox { question }
    UI->>Panel: show_panel() + emit("panel-opened", prefill) + set_focus()
```

### 2.4 Avatar Animation State Machine

```mermaid
stateDiagram-v2
    [*] --> Idle: Companion enabled
    Idle --> Grooming: Periodic fur-cleaning cycle while still
    Grooming --> Idle: Fur cleaning finished
    Idle --> Napping: Undisturbed >= 26s or snoozed
    Napping --> Idle: User interaction / movement wakes cat
    Idle --> Walking: AvatarMove (< 150pt or landing braking)
    Idle --> Running: AvatarMove (>= 150pt bounding stride)
    Running --> Walking: Arrival deceleration (< 52pt)
    Walking --> Idle: Move settled (arrived at dock)
    Idle --> Typing: Scroll / typing accompaniment (paw patting)
    Typing --> Idle: Typing quiet window elapsed
    Idle --> Curious: Focus switch / hover ("curious" | "glance")
    Curious --> Idle: duration_ms elapsed
    Idle --> Alert: AvatarAnimate("alert")
    Alert --> Idle: duration_ms elapsed
    Idle --> Nod: Click / AvatarAnimate("nod")
    Nod --> Idle: duration_ms elapsed
```

---

## 3. Model-Free Multi-Window Attention Working Set (`AttentionWorkingSet`)

### 3.1 Mathematical Formulation

For every visible or recently visited window $w$ at timestamp $t$, the model-free runtime computes:

$$\text{AttentionScore}(w, t) = w_{\text{focus}} + w_{\text{visible\_ratio}} + \sum_{e \in \{\text{Focus}, \text{Click}, \text{HoverScroll}, \text{CursorDwell}\}} \text{weight}(e) \cdot e^{-\lambda (t - t_e)}$$

Where:
- $w_{\text{focus}}$: Base weight when $w$ is the current OS focused window (e.g., $1.0$).
- $w_{\text{visible\_ratio}}$: Spatial co-presence score proportional to $w$'s **unoccluded visible
  area ratio** on its display ($\frac{\text{visible\_area}(w)}{\text{total\_area}(w)}$ after
  subtracting windows above $w$ in Z-order). Unfocused split-screen windows with high unoccluded
  visibility automatically cross the working-set threshold $\theta$.
- $\sum \text{weight}(e) \cdot e^{-\lambda (t - t_e)}$: Temporal interaction heat over recent events
  attributed to $w$:
  - `Focus`: Window visit / focus switch, boosted by dwell duration;
  - `Click`: Mouse click inside $w$;
  - `HoverScroll`: Scroll wheel / trackpad scroll over $w$ (including unfocused hover-scrolling);
  - `CursorDwell`: Pointer resting inside $w$'s unoccluded bounds.

All windows with $\text{AttentionScore}(w, t) \ge \theta$ form the active **`AttentionWorkingSet`**.

### 3.2 Behavioral Guarantees Derived from `AttentionWorkingSet`

1. **Protected Viewports (Split-Screen & Parallel Windows):**
   Every window $w \in \text{AttentionWorkingSet}$ (beyond the primary anchor) contributes its
   exposed rect to `BehaviorEngine`'s obstacle set. When two windows sit side-by-side, the shared
   inner seam is rejected because docking outside one window's inner edge overlaps the neighbor in
   the working set; the avatar docks to the **union outer perimeter** or a safe display corner.
2. **Ping-Pong Anti-Thrashing Hysteresis:**
   When focus alternates between windows $w_1, w_2 \in \text{AttentionWorkingSet}$ within a short
   switching window ($\Delta t_{\text{switch}}$), `BehaviorEngine` enters **Ping-Pong Hold**: if the
   current avatar rect does not intersect any working-set obstacle, cursor, text body, or caret, the
   avatar keeps its current position instead of jumping across windows on every `Cmd+Tab`.
3. **Working-Set Highlight Retention:**
   `PresentationArbiter` tracks the scene/window identity of an active `ShowHighlight`. When the
   user switches keyboard focus from window $A$ to window $B$, if $A$ remains in the active
   `AttentionWorkingSet` and visible on screen, `scene_changed` does **not** clear $A$'s highlight.
4. **Cognitive Flow Bubble Deferral:**
   During rapid ping-pong window switching or active typing bursts, `PresentationArbiter` defers
   non-urgent `ShowBubble` commands (or downgrades them) until the quiet window settles.

---

## 4. UI Shell Surface Topology (`src/ui`)

### 4.1 Three Non-Activating Ambient Windows + Raised Chatbox

| Window Label | Dimensions (Logical) | Lifecycle | Mouse Events (`ignore_cursor_events`) | Focus Behavior |
|---|---|---|---|---|
| `avatar` | `72 × 72` | Persistent while `companion_enabled == true` | `false` on avatar body (`true` when hidden) | Non-activating (`focused(false)`) |
| `bubble` | `280 × 120` | On-demand (`visible(false)` when idle; 0 GPU cost) | `false` while visible; `true` when hidden | Non-activating (`focused(false)`) |
| `highlight` | Bounded to `target: ScreenRect` + margin | On-demand (`visible(false)` when idle; 0 GPU cost) | Always `true` (100% OS click-through) | Non-activating (`focused(false)`) |
| `panel` | `460 × 120..640` (incl. 10 pt transparent margin) | Raised beside the cat on hotkey, tray, avatar click, or bubble expand; follows the cat while open | Normal interactive window | Takes focus on explicit raise |

### 4.2 Bubble Actions & Snooze Semantics

- **Dismiss (`dismiss`):** Immediately hides `bubble` and clears any associated highlight.
- **Snooze (`snooze`):** Immediately hides `bubble` and sets a **5-minute (`300_000 ms`)** snooze
  deadline in the companion coordinator, during which incoming `ShowBubble` commands downgrade to
  silent/animation.
- **Expand (`expand`):** Hides `bubble` and `highlight`, performs pre-UI context & attention freeze
  capture (`recorder.snapshot` + `protocols::api::capture_context`), attaches the bubble's
  conclusion as the initial context/prefill of the conversation, and raises `panel`.

### 4.3 Settings & Tray Integration

- `Settings` persists `companion_enabled: bool` (default `true`, backward-compatible via serde
  default).
- Both the system tray menu (`Show Desktop Companion`) and `settings.html` expose a synchronized
  toggle that immediately shows/hides the companion surfaces and starts/stops the mechanical tick.

### 4.4 Cat-anchored chatbox (#280)

The raised chatbox is the cat's conversation surface. It is anchored to the cat, not to the
cursor, and the window has no drag region of its own.

- **Placement and follow:** on open, the monitor holding the avatar's displayed position and the
  first side with room (right, left, above, below) are chosen at a 10 pt gap; the first
  conversation is sized compact for that choice, and the side is kept while it fits, so the panel
  does not flip while the user types. The monitor the cat was placed on resolves mixed-DPI
  overlap: each monitor's logical rect is divided by its own scale, so a point alone can fall in
  two monitors, and the focused window's display id (not its center point) selects the active
  monitor. The chatbox anchors to the
  position the avatar window is actually showing, re-anchors at most about every 32 ms while the
  cat glides (skipping unchanged positions) and immediately when `resize_panel` changes the
  height. A side flip also turns the cat toward the new side. A speech tail points back at the
  cat; the card uses the warm cream/brown palette, the mini cat face, and a short scale/fade-in
  that `prefers-reduced-motion` disables.
- **Settled cat:** while the chatbox is open, locomotion, cursor avoidance and re-docking are
  frozen for the mechanical tick, and the cat faces the panel. A walk already in flight settles
  at the drawn frame: the engine moves there and the motion leg is zeroed, so the panel cannot be
  chased across the screen. Settling motion frames cannot overwrite the chatbox pose, and the
  focused window's monitor does not clamp the settled cat, so focus on another display cannot
  carry the cat and the open chatbox there.
- **Summon semantics:** when the companion toggle is off, opening the chatbox temporarily shows
  the cat (`summoned`, never persisted) and places its window at the anchored spot immediately,
  even though the motion controller was reset; closing the chatbox hides it again. A snoozed cat
  wakes. Summoning uses the monitor the cat is on, not the cursor's, so a hotkey on another
  display does not teleport it. Turning the companion off while the chatbox is open closes the
  chatbox.
- **Conversation state:** the cat shows `typing` while an answer is pending and `nod` when it
  arrives; every terminal path (success, failure, cancellation, a stopped hunt or a policy
  revocation) ends the typing animation. Each raise from closed still starts a new conversation.
  History and new-conversation stay in the chatbox; settings, companion and quit stay in the
  tray; there is no right-click menu.

The same behavior on Windows uses two driver methods that macOS already implemented:

- `display_bounds`: monitor bounds from `GetMonitorInfoW` divided by the monitor's
  `GetDpiForMonitor` scale, i.e. the global logical points Tauri window positions use, including
  mixed-DPI setups. Because those per-monitor logical rects can overlap, a display is identified
  by its driver bounds or physical rect, never by a bare point, and a walk that crosses displays
  is interpolated in physical pixels so its scale cannot change mid-leg, and a leg rebuilt
  mid-walk continues from the drawn point; the drawn physical point
  is mapped back to that display's logical space for hit-testing, the chatbox anchor and the
  settle-at-drawn-frame path. A placement cached from a display that is no longer connected (or
  whose scale changed) is ignored, and a cat spot on no connected display falls back to the
  cursor's display.
- `visible_windows`: `EnumWindows` in Z-order with visible, non-minimized, non-tool and
  non-cloaked windows only; the desktop/shell windows are skipped, UWP windows resolve through
  their frame host, DWM extended frame bounds exclude the invisible resize border, and
  `CapturePolicy` redacts `app`/`title` while keeping geometry.
