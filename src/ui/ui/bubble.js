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
const dismissBtn = /** @type {HTMLButtonElement} */ (document.getElementById("dismiss-btn"));
const snoozeBtn = /** @type {HTMLButtonElement} */ (document.getElementById("snooze-btn"));
const expandBtn = /** @type {HTMLButtonElement} */ (document.getElementById("expand-btn"));

/** @param {BubbleView} state */
function render(state) {
  personaEl.textContent = state.persona ? `Tweakie · ${state.persona}` : "Tweakie";
  textEl.textContent = state.text || "";
}

dismissBtn.onclick = () => invoke("companion_bubble_action", { action: "dismiss" });
snoozeBtn.onclick = () => invoke("companion_bubble_action", { action: "snooze" });
expandBtn.onclick = () => invoke("companion_bubble_action", { action: "expand" });

listen("bubble-state", (/** @type {{ payload: BubbleView }} */ e) => render(e.payload));
invoke("bubble_state").then(render);
