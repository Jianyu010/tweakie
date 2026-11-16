// @ts-check
// Non-activating Desktop Companion bubble surface.

/** @type {any} */
const TAURI = /** @type {any} */ (window).__TAURI__;
const { invoke } = TAURI.core;
const { listen } = TAURI.event;

/**
 * @typedef {{ visible: boolean, text: string, persona: string | null, ttlMs: number, remainingMs: number }} BubbleView
 */

const personaEl = /** @type {HTMLElement} */ (document.getElementById("persona"));
const textEl = /** @type {HTMLElement} */ (document.getElementById("text"));
const ttlBarEl = /** @type {HTMLElement} */ (document.getElementById("ttl-bar"));
const dismissBtn = /** @type {HTMLButtonElement} */ (document.getElementById("dismiss-btn"));
const snoozeBtn = /** @type {HTMLButtonElement} */ (document.getElementById("snooze-btn"));
const expandBtn = /** @type {HTMLButtonElement} */ (document.getElementById("expand-btn"));

let activeTtlMs = 0;
let activeExpiresAtMs = 0;

function updateTtlBar() {
  if (!ttlBarEl || activeTtlMs <= 0) {
    return;
  }
  const remaining = Math.max(0, activeExpiresAtMs - performance.now());
  const ratio = Math.max(0, Math.min(1, remaining / activeTtlMs));
  ttlBarEl.style.width = `${(ratio * 100).toFixed(1)}%`;
}

/** @param {BubbleView} state */
function render(state) {
  personaEl.textContent = state.persona ? `Tweakie · ${state.persona}` : "Tweakie";
  textEl.textContent = state.text || "";
  if (state.visible && state.ttlMs > 0) {
    activeTtlMs = state.ttlMs;
    activeExpiresAtMs = performance.now() + Math.max(0, state.remainingMs || state.ttlMs);
  } else {
    activeTtlMs = 0;
    activeExpiresAtMs = 0;
    if (ttlBarEl) {
      ttlBarEl.style.width = "0%";
    }
  }
  updateTtlBar();
}

setInterval(updateTtlBar, 66);

dismissBtn.onclick = () => invoke("companion_bubble_action", { action: "dismiss" });
snoozeBtn.onclick = () => invoke("companion_bubble_action", { action: "snooze" });
expandBtn.onclick = () => invoke("companion_bubble_action", { action: "expand" });

listen("bubble-state", (/** @type {{ payload: BubbleView }} */ e) => render(e.payload));
invoke("bubble_state").then(render);
