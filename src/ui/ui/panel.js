// @ts-check
// The ask panel. All state lives in Rust (session.rs); this page renders the `panel-state`
// snapshots it emits and sends user actions back as commands.

/** @type {any} */
const TAURI = /** @type {any} */ (window).__TAURI__;
const { invoke } = TAURI.core;
const { listen } = TAURI.event;

/**
 * @typedef {{ app: string | null, title: string | null, document: string | null,
 *   host: string | null, selectedChars: number | null, screenshot: boolean,
 *   recentActivity: boolean, earlierScreens: number, afterAsking: boolean,
 *   previousTail: boolean, issues: string[] }} ContextSummary
 * @typedef {{ question: string, answer: string }} Turn
 * @typedef {{ inputTokens: number | null, outputTokens: number | null, hourCalls: number,
 *   hourTokens: number }} Usage
 * @typedef {{ context: ContextSummary, notes: string[], turns: Turn[], pending: string | null,
 *   answer: string, status: string | null, error: string | null, busy: boolean,
 *   readOnly: boolean, vision: boolean, usage: Usage | null }} PanelState
 * @typedef {{ id: string, title: string, turns: number, updatedAt: number | null }} HistoryItem
 */

const $ = (/** @type {string} */ id) => /** @type {HTMLElement} */ (document.getElementById(id));
const panel = $("panel");
const input = /** @type {HTMLInputElement} */ ($("question"));
const transcript = $("transcript");
const historyEl = $("history");
const conversation = $("conversation");
const opening = $("opening");
const suggestions = $("suggestions");
const notesBtn = /** @type {HTMLButtonElement} */ ($("notes-btn"));
const statusBtn = /** @type {HTMLButtonElement} */ ($("status-btn"));
const statusLabel = $("status-label");
const contextDetails = $("context-details");
const contextList = $("context-list");
const contextIssues = $("context-issues");
const issueList = $("issue-list");
const contextNotes = $("context-notes");
const detailNotes = $("detail-notes");
const sendBtn = /** @type {HTMLButtonElement} */ ($("send-btn"));
const sendIcon = $("send-icon");
const stopIcon = $("stop-icon");
const live = $("live");

/** @type {PanelState | null} */
let state = null;
let showingHistory = false;
let detailsOpen = false;
let composing = false;
let submitPending = false;
let justStopped = false;
let lastBusy = false;
let wasReadOnly = false;
/** @type {string | null} */
let lastError = null;
let detailsKey = "";

/** @param {PanelState} next */
function render(next) {
  state = next;
  // The backend has answered the submit with a pending/busy/failed state; its own fields now
  // decide whether suggestions are hidden.
  submitPending = false;
  const context = next.context ?? {};
  const notes = next.notes ?? [];
  const turns = (next.turns ?? []).map((t) => turnEl(t.question, t.answer));
  if (next.pending != null) turns.push(turnEl(next.pending, next.answer));
  const progress = progressEl(next);
  if (progress) turns.push(progress);

  const atBottom = transcript.scrollHeight - transcript.scrollTop - transcript.clientHeight < 24;
  transcript.replaceChildren(...turns);
  transcript.hidden = showingHistory || turns.length === 0;
  historyEl.hidden = !showingHistory;

  const showOpening = !showingHistory && turns.length === 0;
  opening.hidden = !showOpening;
  if (showOpening) updateOpening(context);
  conversation.hidden = showingHistory || (!showOpening && turns.length === 0);

  notesBtn.hidden = showingHistory || notes.length === 0;
  if (!notesBtn.hidden) {
    notesBtn.textContent = `${notes.length} ${notes.length === 1 ? "note" : "notes"} — Details`;
    notesBtn.setAttribute("aria-label", `${notes.length} context ${notes.length === 1 ? "note" : "notes"}. Open details.`);
  }

  updateStatus(context, notes);
  renderSuggestions(context);
  updateComposer();
  panel.setAttribute("aria-busy", String(Boolean(next.busy)));
  announce(next);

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
  if (s.error) {
    return Object.assign(document.createElement("div"), {
      className: "error",
      textContent: s.error,
    });
  }
  const label = s.busy && (s.status ?? (s.answer ? null : "Thinking…"));
  if (!label) return null;
  const el = document.createElement("div");
  el.className = "progress muted";
  el.append(Object.assign(document.createElement("span"), { className: "spinner" }), label);
  return el;
}

/** The opening is L0 only: a place and an invitation, never a claim about the content. */
function updateOpening(/** @type {ContextSummary} */ c) {
  const detail = c.document || c.host || c.title;
  const place = c.app && detail ? `${c.app} — ${detail}` : c.app || detail || "";
  const vision = state?.vision === true;
  let line;
  if (place) line = c.app ? `You're in ${place}.` : `You're looking at ${place}.`;
  else if (c.screenshot && !vision) line = "I captured your screen; this model reads text only.";
  else if (c.screenshot) line = "I can see your screen.";
  else if ((c.issues ?? []).length) line = "I can't see your screen.";
  else line = "I'm ready.";

  let hint;
  if (c.selectedChars) hint = "Ask about the selection.";
  else if (c.screenshot && vision) hint = "Ask about what's here.";
  else if (c.screenshot) hint = "Ask about it in words.";
  else if ((c.issues ?? []).length) hint = "You can still type a question.";
  else hint = "Ask me anything.";

  $("opening-line").textContent = line;
  $("opening-hint").textContent = hint;
}

/**
 * The status capsule names only facts the capture actually has. A missing screenshot is shown as
 * an empty dot, not disguised as a count; details carry the reasons.
 */
function updateStatus(/** @type {ContextSummary} */ c, /** @type {string[]} */ notes) {
  const issues = c.issues ?? [];
  const place = [c.app, c.document || c.host || c.title].filter(Boolean).join(" · ");
  let tone = "ok";
  let label = place || "Screen captured";
  if (issues.length) {
    tone = "warn";
    label = c.screenshot ? "Limited context" : "Can't see your screen";
  } else if (!c.screenshot) {
    tone = "off";
    label = place ? `${place} · no screenshot` : "No screenshot";
  }
  statusBtn.className = `status ${tone}`;
  statusLabel.textContent = label;
  let visual = "no screenshot";
  if (c.screenshot) {
    visual = state?.vision === true ? "screenshot attached" : "screenshot captured, not sent";
  }
  let full = [place, visual, ...issues].filter(Boolean).join(" · ");
  if (state?.usage?.inputTokens != null && state.usage.outputTokens != null) {
    full += ` · last call ${state.usage.inputTokens.toLocaleString()} in / ${state.usage.outputTokens.toLocaleString()} out`;
  }
  statusBtn.title = full ? `Context: ${full}` : "Context";
  statusBtn.setAttribute("aria-label", `Context: ${full || "nothing captured"}. Toggle details.`);
  statusBtn.setAttribute("aria-expanded", String(detailsOpen));

  const key = JSON.stringify([c, notes, state?.vision === true, state?.usage]);
  if (key === detailsKey) return;
  detailsKey = key;
  buildDetails(c, notes);
}

/** @param {ContextSummary} c @param {string[]} notes */
function buildDetails(c, notes) {
  /** @type {HTMLElement[]} */
  const rows = [];
  const add = (/** @type {string} */ key, /** @type {string} */ value) => {
    const row = document.createElement("div");
    row.className = "context-row";
    row.append(
      Object.assign(document.createElement("span"), { className: "context-key", textContent: key }),
      Object.assign(document.createElement("span"), { className: "context-value", textContent: value }),
    );
    rows.push(row);
  };
  if (c.app) add("App", c.app);
  if (c.title) add("Window", c.title);
  if (c.document) add("Document", c.document);
  if (c.host) add("Page", c.host);
  if (c.selectedChars != null && c.selectedChars > 0) {
    add("Selection", `${c.selectedChars.toLocaleString()} ${c.selectedChars === 1 ? "character" : "characters"}`);
  }
  let screenshot = "Not available";
  if (c.screenshot) {
    screenshot = state?.vision === true ? "Attached" : "Captured (not sent to this model)";
  }
  add("Screenshot", screenshot);
  if (c.recentActivity) add("Recent activity", "Attached");
  if (c.earlierScreens > 0) add("Earlier screens", String(c.earlierScreens));
  if (c.afterAsking) add("After asking", "Attached");
  if (c.previousTail) add("Previous tail", "Attached");
  // Counts only, never content: this is what the last real model call cost.
  if (state?.usage) {
    const usage = state.usage;
    if (usage.inputTokens != null && usage.outputTokens != null) {
      add("Last call", `${usage.inputTokens.toLocaleString()} in · ${usage.outputTokens.toLocaleString()} out`);
    }
    add(
      "This hour",
      `${usage.hourCalls.toLocaleString()} ${usage.hourCalls === 1 ? "call" : "calls"} · ${usage.hourTokens.toLocaleString()} tokens`,
    );
  }
  contextList.replaceChildren(...rows);

  const issues = c.issues ?? [];
  contextIssues.hidden = issues.length === 0;
  issueList.replaceChildren(...issues.map((issue) => Object.assign(document.createElement("li"), { textContent: issue })));

  contextNotes.hidden = notes.length === 0;
  detailNotes.replaceChildren(...notes.map((note) => Object.assign(document.createElement("li"), { textContent: note })));
}

function setDetails(/** @type {boolean} */ open) {
  detailsOpen = open;
  contextDetails.hidden = !open;
  statusBtn.setAttribute("aria-expanded", String(open));
  panel.classList.toggle("details-open", open);
  fit();
}

/**
 * Suggestions are gated by facts, not by a model conclusion: a document path can offer a file
 * question, a selection can offer a selection question, and only a captured screen can offer a
 * visual one.
 */
function renderSuggestions(/** @type {ContextSummary} */ c) {
  /** @type {string[]} */
  const candidates = [];
  if (c.selectedChars) candidates.push("Explain the selection");
  if (c.document) candidates.push("What's in this file?");
  if (c.host) candidates.push("What's on this page?");
  if (c.screenshot && state?.vision === true) candidates.push("Describe what you see");
  if (candidates.length === 0) {
    const canSee = c.screenshot && state?.vision === true;
    candidates.push(canSee ? "What can you see?" : "What can you help with?");
  }

  const seen = new Set();
  const items = [];
  for (const text of candidates) {
    if (seen.has(text)) continue;
    seen.add(text);
    items.push(text);
    if (items.length === 3) break;
  }
  suggestions.replaceChildren(
    ...items.map((text) => {
      const button = Object.assign(document.createElement("button"), {
        className: "chip",
        type: "button",
        textContent: text,
      });
      button.onclick = () => submitQuestion(text);
      return button;
    }),
  );
}

function updateComposer() {
  const busy = state?.busy === true;
  const readOnly = state?.readOnly === true;
  const text = input.value.trim();
  // Disabling a focused input drops focus to the document body. When a resume turns the card
  // read-only, move focus to a control that can still be used.
  const focusWasInInput = document.activeElement === input;
  const readOnlyEnded = wasReadOnly && !readOnly;
  wasReadOnly = readOnly;
  input.disabled = readOnly;
  if (readOnly && (focusWasInInput || document.activeElement === document.body)) {
    statusBtn.focus();
  } else if (readOnlyEnded && (document.activeElement === statusBtn || document.activeElement === document.body)) {
    // A new conversation from a read-only view arrives as a later state; take focus back once
    // the composer that `focusComposer()` could not use becomes editable.
    input.focus();
  }
  input.placeholder = readOnly
    ? "Read-only conversation"
    : (state?.turns?.length ?? 0) > 0 || state?.pending != null
      ? "Ask a follow-up…"
      : state?.context?.screenshot === true && state?.vision === true
        ? "Ask about what's on your screen…"
        : "Ask me anything…";
  sendBtn.disabled = readOnly || (!busy && !text);
  sendBtn.classList.toggle("stop", busy);
  // `hidden` on SVGElement is not the HTMLElement IDL property; toggle the attribute instead.
  sendIcon.toggleAttribute("hidden", busy);
  stopIcon.toggleAttribute("hidden", !busy);
  sendBtn.title = busy ? "Stop answering (Esc)" : "Send question (Enter)";
  sendBtn.setAttribute("aria-label", busy ? "Stop answering" : "Send question");

  const quiet = Boolean(
    state &&
      !showingHistory &&
      !busy &&
      !readOnly &&
      !submitPending &&
      !state.error &&
      (state.turns?.length ?? 0) === 0 &&
      state.pending == null &&
      text === "",
  );
  const wasHidden = suggestions.hidden;
  suggestions.hidden = !quiet;
  // Typing or sending can hide/show the chip row; the card must shrink or grow with it.
  if (wasHidden !== suggestions.hidden) fit();
}

/** Focuses the composer, or the status capsule when a read-only conversation disabled it. */
function focusComposer() {
  if (!input.disabled) input.focus();
  else statusBtn.focus();
}

function announce(/** @type {PanelState} */ s) {
  if (s.error && s.error !== lastError) {
    live.textContent = s.error;
  } else if (s.busy && !lastBusy) {
    live.textContent = "Tweakie is looking at your screen.";
  } else if (!s.busy && lastBusy) {
    live.textContent = justStopped ? "Answer stopped." : "Answer ready.";
    justStopped = false;
  }
  lastBusy = s.busy;
  lastError = s.error;
}

function submitQuestion(/** @type {string} */ wanted) {
  const question = wanted.trim();
  if (!state || state.busy || state.readOnly || !question) return;
  showingHistory = false;
  setDetails(false);
  submitPending = true;
  input.value = "";
  updateComposer();
  invoke("submit", { question });
  input.focus();
}

function stopAnswer() {
  if (!state?.busy) return;
  justStopped = true;
  invoke("cancel");
}

async function showHistory() {
  setDetails(false);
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
        focusComposer();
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
  requestAnimationFrame(() => invoke("resize_panel", { height: panel.offsetHeight + 20 }));
}

/** @type {string | null} */
let side = null;

/**
 * Points the speech tail at the cat. The side names where the chatbox is relative to the cat; it
 * is chosen at open and may flip when the following card reaches a display edge.
 * @param {unknown} next
 */
function setSide(next) {
  const value = next === "left" || next === "right" || next === "above" || next === "below" ? next : "right";
  if (value === side) return;
  side = value;
  for (const name of ["left", "right", "above", "below"]) panel.classList.toggle(`side-${name}`, name === value);
}

/** Short scale/fade-in on every summon; reduced motion turns it off in CSS. */
function playEntry() {
  panel.classList.remove("enter");
  void panel.offsetWidth;
  panel.classList.add("enter");
}

// The card has no menu of its own: settings, companion and quit live in the tray.
document.addEventListener("contextmenu", (e) => e.preventDefault());

function close() {
  composing = false;
  showingHistory = false;
  setDetails(false);
  invoke("close_panel");
}

function newConversation() {
  if (state?.busy) justStopped = true;
  composing = false;
  showingHistory = false;
  setDetails(false);
  input.value = "";
  invoke("new_conversation");
  focusComposer();
}

input.addEventListener("compositionstart", () => {
  composing = true;
});
input.addEventListener("compositionend", () => {
  composing = false;
});
// An interrupted composition can end without `compositionend` (blur, reopen); never leave
// Enter or Escape owned by a composition that is no longer running.
input.addEventListener("blur", () => {
  composing = false;
});
input.addEventListener("input", () => updateComposer());
input.addEventListener("keydown", (e) => {
  if (e.key !== "Enter") return;
  // Let the IME own Enter while it is composing; otherwise it would send a half-finished word.
  if (e.isComposing || composing) return;
  e.preventDefault();
  if (state?.busy || state?.readOnly) return;
  submitQuestion(input.value);
});
$("ask-row").addEventListener("submit", (e) => {
  e.preventDefault();
  if (composing || state?.busy || state?.readOnly) return;
  submitQuestion(input.value);
});
sendBtn.onclick = () => {
  if (state?.busy) stopAnswer();
  else submitQuestion(input.value);
};

document.addEventListener("keydown", (e) => {
  if (e.key === "Escape" && !e.isComposing && !composing) {
    e.preventDefault();
    if (showingHistory) {
      showingHistory = false;
      if (state) render(state);
      focusComposer();
    } else if (state?.busy) {
      stopAnswer();
    } else {
      close();
    }
    return;
  }
  if (e.key.toLowerCase() === "n" && (e.metaKey || e.ctrlKey)) {
    e.preventDefault();
    newConversation();
  }
});
$("close-btn").onclick = close;
$("new-btn").onclick = newConversation;
$("history-btn").onclick = () => {
  if (showingHistory) {
    showingHistory = false;
    if (state) render(state);
    focusComposer();
  } else {
    showHistory();
  }
};
statusBtn.onclick = () => {
  const open = !detailsOpen;
  setDetails(open);
  if (open) contextDetails.focus();
};
notesBtn.onclick = () => {
  setDetails(true);
  contextDetails.focus();
};
document.addEventListener("pointerdown", (e) => {
  if (!detailsOpen) return;
  const target = /** @type {Node} */ (e.target);
  if (contextDetails.contains(target) || statusBtn.contains(target) || notesBtn.contains(target)) return;
  setDetails(false);
});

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
  composing = false;
  showingHistory = false;
  setDetails(false);
  input.value = typeof opened.prefill === "string" ? opened.prefill : "";
  setSide(opened.side);
  playEntry();
  justStopped = false;
  lastBusy = false;
  lastError = null;
  live.textContent = "";
  // `panel-state` is emitted before this event; re-render so a history view from the previous
  // open cannot survive into the new conversation.
  if (state) render(state);
  else {
    updateComposer();
    fit();
  }
  focusComposer();
});
// The card follows the cat; when it flips to another side near a display edge, the tail flips too.
listen("panel-side", (/** @type {{ payload: string }} */ e) => setSide(e.payload));
// Debug builds' scripted check (TWEAKIE_SMOKE_QUESTION): type the question like a user would.
listen("smoke-question", (/** @type {{ payload: string }} */ e) => {
  input.value = e.payload;
  input.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter" }));
});
window.addEventListener("focus", focusComposer);
invoke("panel_state").then(render);
