// @ts-check
// Read-only click-through highlight overlay surface.

/** @type {any} */
const TAURI = /** @type {any} */ (window).__TAURI__;
const { invoke } = TAURI.core;
const { listen } = TAURI.event;

/**
 * @typedef {{ visible: boolean, label: string | null, ttlMs: number }} HighlightView
 */

const labelEl = /** @type {HTMLElement} */ (document.getElementById("label"));

/** @param {HighlightView} state */
function render(state) {
  if (state.label) {
    labelEl.hidden = false;
    labelEl.textContent = state.label;
  } else {
    labelEl.hidden = true;
    labelEl.textContent = "";
  }
}

listen("highlight-state", (/** @type {{ payload: HighlightView }} */ e) => render(e.payload));
invoke("highlight_state").then(render);
