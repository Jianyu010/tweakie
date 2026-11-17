// @ts-check
// The ask panel. All state lives in Rust (session.rs); this page renders the `panel-state`
// snapshots it emits and sends user actions back as commands.

/** @type {any} */
const TAURI = /** @type {any} */ (window).__TAURI__;
const { invoke } = TAURI.core;
const { listen } = TAURI.event;

/**
 * @typedef {{ question: string, answer: string }} Turn
 * @typedef {{ chip: string, notes: string[], turns: Turn[], pending: string | null,
 *   answer: string, status: string | null, error: string | null, busy: boolean }} PanelState
 * @typedef {{ id: string, title: string, turns: number, updatedAt: number | null }} HistoryItem
 */

const $ = (/** @type {string} */ id) => /** @type {HTMLElement} */ (document.getElementById(id));
const input = /** @type {HTMLInputElement} */ ($("question"));
const transcript = $("transcript");
const historyEl = $("history");

/** @type {PanelState | null} */
let state = null;
let showingHistory = false;

/** @param {PanelState} next */
function render(next) {
  state = next;
  $("chip").textContent = next.chip;
  const notes = $("notes");
  notes.hidden = next.notes.length === 0;
  notes.replaceChildren(...next.notes.map((n) => Object.assign(document.createElement("li"), { textContent: n })));
  input.placeholder = next.turns.length ? "Ask a follow-up…" : "Ask about what's on your screen…";

  const turns = next.turns.map((t) => turnEl(t.question, t.answer));
  if (next.pending !== null) turns.push(turnEl(next.pending, next.answer));
  const progress = progressEl(next);
  if (progress) turns.push(progress);

  const atBottom = transcript.scrollHeight - transcript.scrollTop - transcript.clientHeight < 24;
  transcript.replaceChildren(...turns);
  transcript.hidden = showingHistory || turns.length === 0;
  historyEl.hidden = !showingHistory;
  if (atBottom) transcript.scrollTop = transcript.scrollHeight;
  fit();
}

/** @param {string} question @param {string} answer */
function turnEl(question, answer) {
  const el = document.createElement("div");
  el.className = "turn";
  const q = Object.assign(document.createElement("div"), { className: "q", textContent: question });
  el.append(q);
  if (answer) {
    const a = document.createElement("div");
    a.className = "a";
    a.innerHTML = inlineMarkdown(answer);
    el.append(a);
  }
  return el;
}

/** @param {PanelState} s */
function progressEl(s) {
  if (s.error) return Object.assign(document.createElement("div"), { className: "error", textContent: s.error });
  const label = s.busy && (s.status ?? (s.answer ? null : "Thinking…"));
  if (!label) return null;
  const el = document.createElement("div");
  el.className = "progress muted";
  el.append(Object.assign(document.createElement("span"), { className: "spinner" }), label);
  return el;
}

async function showHistory() {
  /** @type {HistoryItem[]} */
  const items = await invoke("history");
  if (items.length === 0) {
    historyEl.replaceChildren(Object.assign(document.createElement("div"), { className: "muted", textContent: "No past conversations yet." }));
  } else {
    const rows = items.map((item) => {
      const row = document.createElement("button");
      row.className = "past";
      row.append(
        Object.assign(document.createElement("span"), { className: "title", textContent: item.title }),
        Object.assign(document.createElement("span"), { className: "sub", textContent: subtitle(item) }),
      );
      row.onclick = async () => {
        showingHistory = false;
        await invoke("resume", { id: item.id });
        input.focus();
      };
      return row;
    });
    const clear = Object.assign(document.createElement("button"), { className: "link error", textContent: "Clear history" });
    clear.onclick = async () => {
      await invoke("clear_history");
      showHistory();
    };
    historyEl.replaceChildren(...rows, clear);
  }
  showingHistory = true;
  if (state) render(state);
}

/** @param {HistoryItem} item */
function subtitle(item) {
  const count = item.turns === 1 ? "1 turn" : `${item.turns} turns`;
  if (item.updatedAt === null) return count;
  const rtf = new Intl.RelativeTimeFormat(undefined, { numeric: "auto" });
  const seconds = (item.updatedAt - Date.now()) / 1000;
  /** @type {[Intl.RelativeTimeFormatUnit, number][]} */
  const units = [["day", 86400], ["hour", 3600], ["minute", 60]];
  const [unit, size] = units.find(([, s]) => Math.abs(seconds) >= s) ?? ["second", 1];
  return `${count} · ${rtf.format(Math.round(seconds / size), unit)}`;
}

/** Sizes the window to the content, including the transparent margin around the card. */
function fit() {
  requestAnimationFrame(() => invoke("resize_panel", { height: $("panel").offsetHeight + 20 }));
}

/** @type {string | null} */
let side = null;

/**
 * Points the speech tail at the cat. The side names where the chatbox is relative to the cat; it
 * is chosen once when the panel opens and stays fixed with the card.
 * @param {unknown} next
 */
function setSide(next) {
  const value = next === "left" || next === "right" || next === "above" || next === "below" ? next : "right";
  if (value === side) return;
  side = value;
  const panel = $("panel");
  for (const name of ["left", "right", "above", "below"]) panel.classList.toggle(`side-${name}`, name === value);
}

/** Short scale/fade-in on every summon; reduced motion turns it off in CSS. */
function playEntry() {
  const panel = $("panel");
  panel.classList.remove("enter");
  void panel.offsetWidth;
  panel.classList.add("enter");
}

// The card has no menu of its own: settings, companion and quit live in the tray.
document.addEventListener("contextmenu", (e) => e.preventDefault());

function close() {
  invoke("close_panel");
}

input.addEventListener("keydown", (e) => {
  if (e.key === "Enter" && !e.isComposing) {
    e.preventDefault();
    const question = input.value.trim();
    if (!question || state?.busy) return;
    showingHistory = false;
    input.value = "";
    invoke("submit", { question });
  }
});
document.addEventListener("keydown", (e) => {
  if (e.key === "Escape") close();
  if (e.key.toLowerCase() === "n" && (e.metaKey || e.ctrlKey)) {
    e.preventDefault();
    showingHistory = false;
    invoke("new_conversation");
    input.focus();
  }
});
$("close-btn").onclick = close;
$("new-btn").onclick = () => {
  showingHistory = false;
  invoke("new_conversation");
  input.focus();
};
$("history-btn").onclick = () => {
  if (showingHistory) {
    showingHistory = false;
    if (state) render(state);
  } else {
    showHistory();
  }
};

listen("panel-state", (/** @type {{ payload: PanelState }} */ e) => render(e.payload));
// Attendance only: a click, key or wheel in the card keeps the cat settled for a short grace.
// No content is sent; the backend only timestamps the event.
let lastActivitySent = 0;
function noteActivity() {
  const now = performance.now();
  if (now - lastActivitySent < 200) return;
  lastActivitySent = now;
  invoke("chatbox_activity").catch(() => {});
}
for (const type of ["pointerdown", "keydown", "wheel"]) {
  document.addEventListener(type, noteActivity, { passive: true });
}

listen("panel-opened", (/** @type {{ payload: { prefill?: string | null, side?: string } | null }} */ e) => {
  const opened = e.payload ?? {};
  showingHistory = false;
  input.value = typeof opened.prefill === "string" ? opened.prefill : "";
  setSide(opened.side);
  playEntry();
  fit();
  input.focus();
});
// The card is fixed while open. When the unattended cat walks away, the tail would point at empty
// space, so it is hidden until the cat comes back near the card.
listen("panel-tail", (/** @type {{ payload: boolean }} */ e) => {
  $("panel").classList.toggle("detached", !e.payload);
});
// Debug builds' scripted check (TWEAKIE_SMOKE_QUESTION): type the question like a user would.
listen("smoke-question", (/** @type {{ payload: string }} */ e) => {
  input.value = e.payload;
  input.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter" }));
});
window.addEventListener("focus", () => input.focus());
invoke("panel_state").then(render);
