// @ts-check
// The ask panel. All state lives in Rust (session.rs); this page renders the `panel-state`
// snapshots it emits and sends user actions back as commands.

/** @type {any} */
const TAURI = /** @type {any} */ (window).__TAURI__;
const { invoke } = TAURI.core;
const { listen } = TAURI.event;

/**
 * @typedef {{ tool: string, locator: string | null, position: [string, string][],
 *   attention: [string, string][], freshness: string, bodyChars: number,
 *   totalChars: number, truncated: boolean }} ReaderSummary
 * @typedef {{ events: number, focus: number, clicks: number, scrolls: number,
 *   seconds: number, spans: number }} RecorderSummary
 * @typedef {{ app: string | null, title: string | null, document: string | null,
 *   host: string | null, selectedChars: number | null, screenshot: boolean,
 *   recentActivity: boolean, earlierScreens: number, afterAsking: boolean,
 *   previousTail: boolean, issues: string[], reader: ReaderSummary | null,
 *   recorder: RecorderSummary }} ContextSummary
 * @typedef {{ question: string, answer: string, toolCalls?: number }} Turn
 * @typedef {{ inputTokens: number | null, outputTokens: number | null, hourCalls: number,
 *   hourTokens: number }} Usage
 * @typedef {{ rounds: number, toolCalls: number, inputTokens: number, outputTokens: number }} RunUsage
 * @typedef {{ state: "done", rung: string, dispatched: boolean, verified: boolean }
 *   | { state: "needsConfirmation" } | { state: "needsAuthorization" }
 *   | { state: "notDone", kind: string, message: string }
 *   | { state: "dismissed" }} ActionOutcome
 * @typedef {{ perSession: number, perHour: number }} GrantBudget
 * @typedef {{ verb: string, target: string }} ActionStep
 * @typedef {{ app: string, verb: string, target: string, steps?: ActionStep[], mode: string,
 *   ticket: string | null, needsAuthorization: boolean, irreversible: boolean,
 *   grantBudget: GrantBudget | null, outcome: ActionOutcome | null }} ActionView
 * @typedef {{ context: ContextSummary, notes: string[], turns: Turn[], pending: string | null,
 *   answer: string, status: string | null, error: string | null, busy: boolean,
 *   readOnly: boolean, vision: boolean, reading: boolean, usage: Usage | null,
 *   mode: string, agentLoopAvailable: boolean, agentLoopReason: string | null,
 *   runUsage: RunUsage | null, action: ActionView | null,
 *   actionsStopped: boolean, imageConsent: string, textFloorTokens: number,
 *   conversationEpoch: number }} PanelState
 * @typedef {{ body: string, subject: string, recipient: string, context: string,
 *   source: string, commentary: string }} DraftCard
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
const modeRow = $("mode-row");
const modeDirect = /** @type {HTMLButtonElement} */ ($("mode-direct"));
const modeSteps = /** @type {HTMLButtonElement} */ ($("mode-steps"));
const modeHint = $("mode-hint");
const shotGroup = $("shot-group");
const shotAuto = /** @type {HTMLButtonElement} */ ($("shot-auto"));
const shotInclude = /** @type {HTMLButtonElement} */ ($("shot-include"));
const shotExclude = /** @type {HTMLButtonElement} */ ($("shot-exclude"));
const shotHint = $("shot-hint");
const actionCard = $("action-card");
const actionTitle = $("action-title");
const actionDetail = $("action-detail");
const actionQuiet = $("action-quiet");
const actionAuth = $("action-auth");
const actionOutcome = $("action-outcome");
const actionButtons = $("action-buttons");
const actionConfirm = /** @type {HTMLButtonElement} */ ($("action-confirm"));
const actionSession = /** @type {HTMLButtonElement} */ ($("action-session"));
const actionAlways = /** @type {HTMLButtonElement} */ ($("action-always"));
const actionDismiss = /** @type {HTMLButtonElement} */ ($("action-dismiss"));
const actionsBtn = /** @type {HTMLButtonElement} */ ($("actions-btn"));
const actionsStopIcon = $("actions-stop-icon");
const actionsResumeIcon = $("actions-resume-icon");
const draftCard = $("draft-card");
const draftCommentary = $("draft-commentary");
const draftMeta = $("draft-meta");
const draftRecipientRow = $("draft-recipient-row");
const draftRecipient = $("draft-recipient");
const draftSubjectRow = $("draft-subject-row");
const draftSubject = $("draft-subject");
const draftContextRow = $("draft-context-row");
const draftContext = $("draft-context");
const draftSourceRow = $("draft-source-row");
const draftSource = $("draft-source");
const draftBody = $("draft-body");
const draftCopy = /** @type {HTMLButtonElement} */ ($("draft-copy"));
const draftDismiss = /** @type {HTMLButtonElement} */ ($("draft-dismiss"));
const draftStatus = $("draft-status");

/** @type {PanelState | null} */
let state = null;
let showingHistory = false;
/** Bumped whenever history is left, so a list refresh still loading cannot re-open it. */
let historyRefresh = 0;
/** Bumped when history is left, so a clear completion only updates the visit it began in. */
let historyVisit = 0;
/** Closes the open Clear history confirmation, if one is on screen (Escape calls it first). */
/** @type {(() => void) | null} */
let cancelClearConfirm = null;

/** Leaves the history view and invalidates any refresh that is still loading. */
function leaveHistory() {
  showingHistory = false;
  historyRefresh += 1;
  historyVisit += 1;
  cancelClearConfirm = null;
}
let detailsOpen = false;
let composing = false;
let submitPending = false;
let justStopped = false;
let lastBusy = false;
let wasReadOnly = false;
/** @type {string | null} */
let lastError = null;
let detailsKey = "";
/** Why the last mode switch was refused; the panel state does not carry a refusal. */
/** @type {string | null} */
let modeError = null;
/** The one-shot screenshot choice for the next ask: "auto", "include" or "exclude". */
/** @type {"auto" | "include" | "exclude"} */
let shotChoice = "auto";
/** The conversation the choice belongs to; a changed epoch drops a stale selection. */
/** @type {number | null} */
let shotEpoch = null;
/** The draft card shown by this open; only its body is ever copied. */
/** @type {DraftCard | null} */
let openedDraft = null;

/** @param {PanelState} next */
function render(next) {
  state = next;
  // A replaced conversation (new, resumed, policy reset, deleted-open row) ends the previous
  // conversation's one-shot choice even when no panel-open event follows.
  const epoch = Number(next.conversationEpoch ?? 0);
  if (shotEpoch !== null && shotEpoch !== epoch) shotChoice = "auto";
  shotEpoch = epoch;
  // A refusal explains the last attempt, not this view: any re-render (a state push, reopening
  // the panel, entering or leaving History) answers it (#442 review F3).
  modeError = null;
  // The backend has answered the submit with a pending/busy/failed state; its own fields now
  // decide whether suggestions are hidden.
  submitPending = false;
  const context = next.context ?? {};
  const notes = next.notes ?? [];
  const turns = (next.turns ?? []).map((t) => turnEl(t.question, t.answer, t.toolCalls));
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
    notesBtn.textContent = tn(
      "panel.notes.button",
      notes.length,
      `${notes.length} note — Details`,
      `${notes.length} notes — Details`,
    );
    notesBtn.setAttribute(
      "aria-label",
      tn(
        "panel.notes.aria",
        notes.length,
        `${notes.length} context note. Open details.`,
        `${notes.length} context notes. Open details.`,
      ),
    );
  }

  updateStatus(context, notes);
  renderSuggestions(context);
  updateMode();
  updateShot();
  updateAction();
  updateActionControls();
  updateComposer();
  panel.setAttribute("aria-busy", String(Boolean(next.busy)));
  announce(next);

  if (atBottom) transcript.scrollTop = transcript.scrollHeight;
  fit();
}

/** @param {string} question @param {string} answer @param {number} [toolCalls] */
function turnEl(question, answer, toolCalls = 0) {
  const el = document.createElement("div");
  el.className = "turn";
  // A conversation opened from a proactive bubble starts with the cat's remark: an assistant
  // turn with no user question. Render it as the cat speaking, never as an empty user line.
  if (question.trim()) {
    const q = Object.assign(document.createElement("div"), { className: "q", textContent: question });
    el.append(q);
  } else {
    el.classList.add("assistant");
  }
  if (answer) {
    const a = document.createElement("div");
    a.className = "a";
    a.innerHTML = inlineMarkdown(answer);
    el.append(a);
  }
  if (answer && toolCalls > 0) {
    const meta = Object.assign(document.createElement("div"), {
      className: "a-meta muted",
      textContent: tn(
        "panel.turn.tool_calls",
        toolCalls,
        `${toolCalls} tool call`,
        `${toolCalls} tool calls`,
      ),
    });
    el.append(meta);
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
  const label = s.busy && (s.status ?? (s.answer ? null : t("panel.thinking", "Thinking…")));
  if (!label) return null;
  const el = document.createElement("div");
  el.className = "progress muted";
  el.append(Object.assign(document.createElement("span"), { className: "spinner" }), label);
  return el;
}

/** The reader's freshness word is data; the page names it in the interface language. */
const FRESHNESS = {
  live: ["panel.freshness.live", "Live"],
  saved: ["panel.freshness.saved", "Saved"],
  stale: ["panel.freshness.stale", "Stale"],
  unknown: ["panel.freshness.unknown", "Unknown"],
};

/** @param {string} value */
function freshnessLabel(value) {
  const pair = FRESHNESS[value];
  return pair ? t(pair[0], pair[1]) : value;
}

/** The opening is L0 only: a place and an invitation, never a claim about the content. */
function updateOpening(/** @type {ContextSummary} */ c) {
  const detail = c.document || c.host || c.title;
  const place = c.app && detail ? `${c.app} — ${detail}` : c.app || detail || "";
  let line;
  if (place) {
    line = c.app
      ? tf(t("panel.opening.in", "You're in {place}."), { place })
      : tf(t("panel.opening.looking-at", "You're looking at {place}."), { place });
  } else if ((c.issues ?? []).length) {
    line = t("panel.opening.cannot-see", "I can't see your screen.");
  } else {
    line = t("panel.opening.ready", "I'm ready.");
  }

  let hint;
  if (c.selectedChars) hint = t("panel.hint.selection", "Ask about the selection.");
  else if ((c.issues ?? []).length) hint = t("panel.hint.type", "You can still type a question.");
  else hint = t("panel.hint.anything", "Ask me anything.");

  $("opening-line").textContent = line;
  $("opening-hint").textContent = hint;
}

/** `3200` -> `3.2k`; counts stay short enough for the one line. */
function compact(/** @type {number} */ n) {
  if (n < 1_000) return String(n);
  const k = (n / 1_000).toFixed(1);
  return `${k.endsWith(".0") ? k.slice(0, -2) : k}k`;
}

/**
 * The status capsule names only facts the capture actually has, grouped by where they came
 * from (spec §3.1): place, the reader's body, and the recorder's events. Details carry the
 * reasons and the sources' own fields.
 */
function updateStatus(/** @type {ContextSummary} */ c, /** @type {string[]} */ notes) {
  const issues = c.issues ?? [];
  const reader = c.reader ?? null;
  const recorder = c.recorder ?? { events: 0 };
  const place = [c.app, c.document || c.host || c.title].filter(Boolean).join(" · ");
  const reading = state?.reading === true;
  // A payload that already carries the read wins over the flag: the completion task can apply
  // a read between the snapshot taking `reading` and the panel seeing it, and the pill must not
  // contradict the details in that gap.
  const body = reader
    ? tf(t("panel.status.body", "Body {body}/{total}"), {
        body: compact(reader.bodyChars),
        total: compact(reader.totalChars),
      })
    : reading
      ? t("panel.status.body-reading", "Body reading…")
      : t("panel.status.body-none", "Body 0");
  const events = tf(t("panel.status.events", "Events {count}"), {
    count: Number(recorder.events ?? 0).toLocaleString(I18N_LOCALE),
  });
  const tone = issues.length ? "warn" : "ok";
  statusBtn.className = `status ${tone}`;
  statusLabel.textContent = [place, body, events].filter(Boolean).join(" · ");
  let full = [place, body, events, ...issues].filter(Boolean).join(" · ");
  if (state?.usage?.inputTokens != null && state.usage.outputTokens != null) {
    full += ` · ${tf(t("panel.status.last-call", "last call {input} in / {output} out"), {
      input: state.usage.inputTokens.toLocaleString(I18N_LOCALE),
      output: state.usage.outputTokens.toLocaleString(I18N_LOCALE),
    })}`;
  }
  statusBtn.title = full ? tf(t("panel.status.context", "Context: {full}"), { full }) : t("panel.status.context-title", "Context");
  statusBtn.setAttribute(
    "aria-label",
    full
      ? tf(t("panel.status.context-aria", "Context: {full}. Toggle details."), { full })
      : t("panel.status.context-aria-empty", "Context: nothing captured. Toggle details."),
  );
  statusBtn.setAttribute("aria-expanded", String(detailsOpen));

  const key = JSON.stringify([
    c,
    notes,
    state?.vision === true,
    state?.reading === true,
    state?.usage,
    state?.runUsage,
  ]);
  if (key === detailsKey) return;
  detailsKey = key;
  buildDetails(c, notes);
}

/**
 * The expanded status, grouped by source (spec §3.1): Sensors, Reader, Recorder, then usage,
 * issues and hunt notes. The reader's body is counts only; its text never reaches the panel.
 * @param {ContextSummary} c @param {string[]} notes
 */
function buildDetails(c, notes) {
  /** @type {HTMLElement[]} */
  const rows = [];
  const group = (/** @type {string} */ title) => {
    rows.push(Object.assign(document.createElement("h2"), { textContent: title }));
  };
  const add = (/** @type {string} */ key, /** @type {string} */ value) => {
    const row = document.createElement("div");
    row.className = "context-row";
    row.append(
      Object.assign(document.createElement("span"), { className: "context-key", textContent: key }),
      Object.assign(document.createElement("span"), { className: "context-value", textContent: value }),
    );
    rows.push(row);
  };
  /** @param {[string, string][]} pairs */
  const pairsText = (pairs) => pairs.map(([key, value]) => `${key}=${value}`).join(" · ");

  group(t("panel.details.sensors", "Sensors"));
  if (c.app) add(t("panel.details.app", "App"), c.app);
  if (c.title) add(t("panel.details.window", "Window"), c.title);
  if (c.document) add(t("panel.details.document", "Document"), c.document);
  if (c.host) add(t("panel.details.page", "Page"), c.host);
  if (c.selectedChars != null && c.selectedChars > 0) {
    add(
      t("panel.details.selection", "Selection"),
      tn(
        "panel.details.characters",
        c.selectedChars,
        `${c.selectedChars.toLocaleString(I18N_LOCALE)} character`,
        `${c.selectedChars.toLocaleString(I18N_LOCALE)} characters`,
      ),
    );
  }
  if (c.recentActivity) {
    add(t("panel.details.recent-activity", "Recent activity"), t("panel.details.attached", "Attached"));
  }
  if (c.earlierScreens > 0) {
    add(t("panel.details.earlier-screens", "Earlier screens"), String(c.earlierScreens));
  }
  if (c.afterAsking) {
    add(t("panel.details.after-asking", "After asking"), t("panel.details.attached", "Attached"));
  }
  if (c.previousTail) {
    add(t("panel.details.previous-tail", "Previous tail"), t("panel.details.attached", "Attached"));
  }

  group(t("panel.details.reader", "Reader"));
  const reader = c.reader ?? null;
  if (reader) {
    add(t("panel.details.tool", "Tool"), reader.tool);
    if (reader.locator) add(t("panel.details.locator", "Locator"), reader.locator);
    if (reader.position.length > 0) {
      add(t("panel.details.position", "Position"), pairsText(reader.position));
    }
    if (reader.attention.length > 0) {
      add(t("panel.details.attention", "Attention"), pairsText(reader.attention));
    }
    add(t("panel.details.freshness", "Freshness"), freshnessLabel(reader.freshness));
    add(
      t("panel.details.body", "Body"),
      tf(
        t("panel.details.body-value", "{body} / {total} characters{truncated}"),
        {
          body: reader.bodyChars.toLocaleString(I18N_LOCALE),
          total: reader.totalChars.toLocaleString(I18N_LOCALE),
          truncated: reader.truncated ? t("panel.details.truncated", " (truncated)") : "",
        },
      ),
    );
  } else {
    add(
      t("panel.details.body", "Body"),
      state?.reading === true ? t("panel.details.reading", "Reading…") : t("panel.details.not-read", "Not read"),
    );
  }

  group(t("panel.details.recorder", "Recorder"));
  const recorder = c.recorder ?? { events: 0, focus: 0, clicks: 0, scrolls: 0, seconds: 0, spans: 0 };
  const breakdown = [
    recorder.focus > 0 ? tf(t("panel.details.focus", "focus {count}"), { count: recorder.focus }) : "",
    recorder.clicks > 0 ? tf(t("panel.details.click", "click {count}"), { count: recorder.clicks }) : "",
    recorder.scrolls > 0 ? tf(t("panel.details.scroll", "scroll {count}"), { count: recorder.scrolls }) : "",
  ].filter(Boolean);
  add(
    t("panel.details.events", "Events"),
    breakdown.length > 0 ? `${recorder.events} (${breakdown.join(" · ")})` : String(recorder.events),
  );
  add(t("panel.details.span", "Span"), tf(t("panel.details.span-seconds", "{seconds} s"), { seconds: recorder.seconds }));
  add(
    t("panel.details.text-ring", "Text ring"),
    tn(
      "panel.details.entries",
      recorder.spans,
      `${recorder.spans.toLocaleString(I18N_LOCALE)} entry`,
      `${recorder.spans.toLocaleString(I18N_LOCALE)} entries`,
    ),
  );

  // Counts only, never content: what this answer cost and what the last real call cost.
  if (state?.usage || state?.runUsage) {
    group(t("panel.details.usage", "Usage"));
    const run = state.runUsage;
    if (run) {
      const rounds = tn("panel.details.run-rounds", run.rounds, "1 round", `${run.rounds} rounds`);
      const calls = tn(
        "panel.details.run-tool-calls",
        run.toolCalls,
        "1 tool call",
        `${run.toolCalls} tool calls`,
      );
      const tokens = tf(t("panel.details.run-tokens", "{input} in / {output} out tokens"), {
        input: run.inputTokens.toLocaleString(I18N_LOCALE),
        output: run.outputTokens.toLocaleString(I18N_LOCALE),
      });
      add(t("panel.details.this-answer", "This answer"), `${rounds} · ${calls} · ${tokens}`);
    }
    const usage = state.usage;
    if (usage) {
      if (usage.inputTokens != null && usage.outputTokens != null) {
        add(
          t("panel.details.last-call", "Last call"),
          tf(t("panel.details.in-out", "{input} in · {output} out"), {
            input: usage.inputTokens.toLocaleString(I18N_LOCALE),
            output: usage.outputTokens.toLocaleString(I18N_LOCALE),
          }),
        );
      }
      add(
        t("panel.details.this-hour", "This hour"),
        tf(
          tn(
            "panel.details.hour",
            usage.hourCalls,
            `${usage.hourCalls.toLocaleString(I18N_LOCALE)} call · ${usage.hourTokens.toLocaleString(I18N_LOCALE)} tokens`,
            `${usage.hourCalls.toLocaleString(I18N_LOCALE)} calls · ${usage.hourTokens.toLocaleString(I18N_LOCALE)} tokens`,
          ),
          { tokens: usage.hourTokens.toLocaleString(I18N_LOCALE) },
        ),
      );
    }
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
  if (c.selectedChars) {
    candidates.push(t("panel.suggestion.selection", "Explain the selection"));
  }
  if (c.document) candidates.push(t("panel.suggestion.file", "What's in this file?"));
  if (c.host) candidates.push(t("panel.suggestion.page", "What's on this page?"));
  if (candidates.length === 0) {
    candidates.push(t("panel.suggestion.can-help", "What can you help with?"));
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

/**
 * Shows the structured draft a tray item opened. The card is not part of the conversation
 * state: any new open, ask, history view or close replaces it. A payload without a visible body
 * is not a draft, so it shows no card and no copy button.
 * @param {DraftCard | null} draft
 */
function showDraft(draft) {
  const text = (/** @type {unknown} */ value) => (typeof value === "string" ? value : "");
  openedDraft = draft && text(draft.body).trim() !== "" ? draft : null;
  draftCard.hidden = openedDraft === null;
  if (!openedDraft) {
    // The card was the only reason the invitation chips were hidden; dismissing it restores
    // the fresh-panel view even when no state push follows. Re-measure in every case: with a
    // conversation shown the suggestion row does not flip, so `updateComposer` would not.
    if (state) updateComposer();
    fit();
    return;
  }
  draftCommentary.textContent = text(openedDraft.commentary);
  draftCommentary.hidden = draftCommentary.textContent === "";
  /** @param {HTMLElement} row @param {HTMLElement} valueEl @param {unknown} value */
  const field = (row, valueEl, value) => {
    const content = text(value);
    valueEl.textContent = content;
    row.hidden = content === "";
  };
  field(draftRecipientRow, draftRecipient, openedDraft.recipient);
  field(draftSubjectRow, draftSubject, openedDraft.subject);
  field(draftContextRow, draftContext, openedDraft.context);
  field(draftSourceRow, draftSource, openedDraft.source);
  draftMeta.hidden = [draftRecipientRow, draftSubjectRow, draftContextRow, draftSourceRow].every(
    (row) => row.hidden,
  );
  draftBody.textContent = openedDraft.body;
  draftCopy.textContent = t("panel.draft.copy", "Copy text");
  draftCopy.disabled = false;
  draftStatus.textContent = "";
  draftStatus.className = "draft-status";
  if (state) updateComposer();
  else fit();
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
    ? t("panel.composer.read-only", "Read-only conversation")
    : (state?.turns?.length ?? 0) > 0 || state?.pending != null
      ? t("panel.composer.follow-up", "Ask a follow-up…")
      : t("panel.composer.anything", "Ask me anything…");
  sendBtn.disabled = readOnly || (!busy && !text);
  sendBtn.classList.toggle("stop", busy);
  // `hidden` on SVGElement is not the HTMLElement IDL property; toggle the attribute instead.
  sendIcon.toggleAttribute("hidden", busy);
  stopIcon.toggleAttribute("hidden", !busy);
  sendBtn.title = busy
    ? t("panel.composer.stop-title", "Stop answering (Esc)")
    : t("panel.composer.send-title", "Send question (Enter)");
  sendBtn.setAttribute(
    "aria-label",
    busy ? t("panel.composer.stop", "Stop answering") : t("panel.composer.send", "Send question"),
  );

  const quiet = Boolean(
    state &&
      !showingHistory &&
      !busy &&
      !readOnly &&
      !submitPending &&
      !state.error &&
      openedDraft === null &&
      (state.turns?.length ?? 0) === 0 &&
      state.pending == null &&
      text === "",
  );
  const wasHidden = suggestions.hidden;
  suggestions.hidden = !quiet;
  // Typing or sending can hide/show the chip row; the card must shrink or grow with it.
  if (wasHidden !== suggestions.hidden) fit();
}

/**
 * The answer-mode control. The two labels name the execution shape; the loop is a capability the
 * connected agent either has or does not, and the mode itself never grants a tool permission.
 * A read-only past conversation has no control at all.
 */
function updateMode() {
  const readOnly = state?.readOnly === true;
  modeRow.hidden = showingHistory || readOnly;
  if (modeRow.hidden) {
    modeHint.hidden = true;
    return;
  }
  const available = state?.agentLoopAvailable === true;
  const mode = state?.mode === "agent-loop" ? "agent-loop" : "single-turn";
  modeDirect.setAttribute("aria-pressed", String(mode === "single-turn"));
  modeSteps.setAttribute("aria-pressed", String(mode === "agent-loop"));
  modeSteps.disabled = !available;
  modeSteps.title = available ? "" : (state?.agentLoopReason ?? "");
  let hint = modeError;
  let kind = modeError ? "warn" : "";
  if (!hint) {
    if (available) {
      hint = t(
        "panel.mode.hint",
        "Step by step runs several model calls with Tweakie's tools. The mode itself grants no permission.",
      );
    } else {
      hint =
        state?.agentLoopReason ??
        t("panel.mode.unavailable", "Step-by-step is unavailable with this agent.");
      kind = "warn";
    }
  }
  modeHint.className = kind ? `mode-hint ${kind}` : "mode-hint";
  modeHint.textContent = hint;
  modeHint.hidden = hint === "";
}

/**
 * The one-shot screenshot choice. Auto follows the saved policy and names what that currently
 * does; Include or Exclude overrides this question only and resets after sending. A text-only
 * model disables the whole group with the reason.
 */
function updateShot() {
  const readOnly = state?.readOnly === true;
  const visible = !showingHistory && !readOnly;
  shotGroup.hidden = !visible;
  if (!visible) {
    shotHint.hidden = true;
    return;
  }
  const vision = state?.vision === true;
  // A hidden choice must not reappear when a vision-capable model returns.
  if (!vision) shotChoice = "auto";
  shotGroup.setAttribute("aria-disabled", String(!vision));
  const pressed = vision ? shotChoice : "auto";
  shotAuto.setAttribute("aria-pressed", String(pressed === "auto"));
  shotInclude.setAttribute("aria-pressed", String(pressed === "include"));
  shotExclude.setAttribute("aria-pressed", String(pressed === "exclude"));
  shotInclude.classList.toggle("override", vision && pressed === "include");
  shotExclude.classList.toggle("override", vision && pressed === "exclude");
  for (const button of [shotAuto, shotInclude, shotExclude]) button.disabled = !vision;
  let hint = "";
  let kind = "";
  if (!vision) {
    hint = t(
      "panel.shot.unavailable",
      "This model does not accept images, so a screenshot cannot be attached.",
    );
    kind = "warn";
  } else if (shotChoice === "include") {
    hint = t(
      "panel.shot.hint-include",
      "This question brings a screenshot, taken when you send (Tweakie’s own windows stay out). It resets to Auto after sending.",
    );
  } else if (shotChoice === "exclude") {
    hint = t(
      "panel.shot.hint-exclude",
      "This question sends no screenshot and takes none. It resets to Auto after sending.",
    );
  } else {
    const consent = state?.imageConsent ?? "fallback";
    const floor = Number(state?.textFloorTokens ?? 0);
    if (consent === "never") {
      hint = t(
        "panel.shot.hint-auto-never",
        "Follows settings: no screenshot by default; choose Include to attach one for this question only.",
      );
    } else if (consent === "always") {
      hint = t(
        "panel.shot.hint-auto-always",
        "Follows settings: every question includes a screenshot. This choice applies to this question only.",
      );
    } else if (floor > 0) {
      hint = tf(
        t(
          "panel.shot.hint-auto-thin",
          "Follows settings: screenshot only when the text is thin (under {floor} estimated tokens). This choice applies to this question only.",
        ),
        { floor },
      );
    } else {
      hint = t(
        "panel.shot.hint-auto",
        "Follows settings: screenshot when the text is thin. This choice applies to this question only.",
      );
    }
  }
  shotHint.className = kind ? `shot-hint ${kind}` : "shot-hint";
  shotHint.textContent = hint;
  shotHint.hidden = hint === "";
}

/** @param {"auto" | "include" | "exclude"} choice */
function chooseShot(choice) {
  if (!state || state.readOnly === true || state.vision !== true) return;
  shotChoice = choice;
  updateShot();
  fit();
}

/** A readable app name from the stable id: a Windows path ends in the executable, a bundle id
 * keeps its last part. The card is a glance, not a policy statement. */
function appLabel(/** @type {string} */ id) {
  const parts = id.split(/[\\/]/).filter(Boolean);
  return parts.length > 0 ? parts[parts.length - 1] : id;
}

/** The verb in the user's words; an unknown one stays as the model wrote it. */
function verbLabel(/** @type {string} */ verb) {
  if (verb === "invoke") return t("panel.action.verb-invoke", "Press");
  if (verb === "set-value") return t("panel.action.verb-set-value", "Set value");
  if (verb === "content.edit") return t("panel.action.verb-content-edit", "Edit document");
  if (verb === "batch") return t("panel.action.verb-batch", "Batch");
  return verb;
}

/**
 * The action card: what the agent asked for, and — only while the action waits — Confirm and
 * Dismiss. The target is the structural reference the model read, never page text or arguments.
 */
function updateAction() {
  const action = showingHistory ? null : (state?.action ?? null);
  actionCard.hidden = action == null;
  if (!action) return;
  const steps = action.steps ?? [];
  actionTitle.textContent = steps.length > 0
    ? tf(
        t("panel.action.batch-title", "Batch of {count} actions in {app}"),
        { count: steps.length, app: appLabel(action.app) },
      )
    : tf(
        t("panel.action.title", "{verb} in {app}"),
        { verb: verbLabel(action.verb), app: appLabel(action.app) },
      );
  // A batch previews every step on the same card; one action shows its structural target.
  actionDetail.textContent = steps.length > 0
    ? steps.map((step) => `${verbLabel(step.verb)} — ${step.target}`).join("\n")
    : action.target;
  actionDetail.hidden = actionDetail.textContent === "";
  const pendingTicket = action.ticket != null;
  // A first write with no grant asks for permission instead of a ticket.
  const pendingAuth = action.needsAuthorization === true && action.outcome == null;
  // An irreversible verb gets one confirmation card: the click grants it for this conversation
  // and runs the action the card already names, with no standing "always" choice.
  const mergedConfirm = pendingAuth && action.irreversible === true;
  const pending = pendingTicket || pendingAuth;
  actionQuiet.hidden = !pendingTicket;
  actionButtons.hidden = !pending;
  actionConfirm.hidden = !pendingTicket;
  actionConfirm.disabled = !pendingTicket;
  actionSession.hidden = !pendingAuth;
  actionSession.disabled = !pendingAuth;
  actionSession.textContent = mergedConfirm
    ? t("panel.action.confirm-merged", "Confirm")
    : t("panel.action.session", "This conversation");
  actionAlways.hidden = !pendingAuth || mergedConfirm;
  // A standing authorization was refused because the verb is irreversible now; keep the choice
  // visible but disabled so it cannot look unresponsive.
  actionAlways.disabled = !pendingAuth || mergedConfirm || action.alwaysRefused === true;
  actionDismiss.disabled = !pending;
  actionAuth.hidden = !pendingAuth;
  if (!pendingAuth) actionAuth.textContent = "";
  if (mergedConfirm) {
    actionAuth.textContent = t(
      "panel.action.confirm-note",
      "Confirming runs this action once; it asks again before the next one.",
    );
  } else if (pendingAuth && action.alwaysRefused === true) {
    actionAuth.textContent = t(
      "panel.action.always-refused",
      "This action must be confirmed each time, so Always is unavailable. Choose This conversation to confirm and authorize it once.",
    );
  } else if (pendingAuth) {
    const budget = action.grantBudget;
    actionAuth.textContent = budget
      ? tf(
          t(
            "panel.action.auth-note",
            "Allowing runs this action without asking again: up to {session} actions in this conversation and {hour} per hour.",
          ),
          { session: budget.perSession, hour: budget.perHour },
        )
      : t("panel.action.auth-note-generic", "Allowing runs this action without asking again.");
  }
  const outcome = action.outcome;
  let text = "";
  let warn = false;
  if (outcome?.state === "done") {
    text = outcome.verified
      ? tf(t("panel.action.done-verified", "Done via {rung} — the change was observed."), { rung: outcome.rung })
      : tf(t("panel.action.done-unverified", "Done via {rung} — sent, but the change was not observed."), { rung: outcome.rung });
    warn = !outcome.verified;
  } else if (outcome?.state === "notDone") {
    text = tf(t("panel.action.not-done", "Did not run ({kind}): {message}"), {
      kind: outcome.kind,
      message: outcome.message,
    });
    warn = true;
  } else if (outcome?.state === "needsAuthorization") {
    text = t("panel.action.needs-authorization", "Waiting for your permission.");
  } else if (outcome?.state === "dismissed") {
    text = t("panel.action.dismissed", "Dismissed — nothing ran.");
  }
  actionOutcome.textContent = text;
  actionOutcome.hidden = text === "";
  actionOutcome.className = warn ? "warn" : "";
}

/** The header's e-stop control: one button that stops, and resumes once stopped. */
function updateActionControls() {
  const stopped = state?.actionsStopped === true;
  actionsStopIcon.toggleAttribute("hidden", stopped);
  actionsResumeIcon.toggleAttribute("hidden", !stopped);
  actionsBtn.classList.toggle("stopped", stopped);
  actionsBtn.title = stopped
    ? t("panel.actions-btn.resume-title", "Resume actions")
    : t("panel.actions-btn.stop-title", "Stop actions");
  actionsBtn.setAttribute(
    "aria-label",
    stopped
      ? t("panel.actions-btn.resume-aria", "Resume actions")
      : t("panel.actions-btn.stop-aria", "Stop actions"),
  );
}

/** @param {string} mode */
async function chooseMode(mode) {
  if (!state || state.readOnly === true || state.mode === mode) return;
  try {
    // The command emits a fresh panel state on success, which re-renders both buttons.
    await invoke("set_mode", { mode });
  } catch (error) {
    // A refusal changes nothing: the buttons keep the stored mode and the hint says why. The
    // taller warning can need more room than the fixed chatbox had (#442 review F3).
    modeError = typeof error === "string" ? error : String(error);
    updateMode();
    fit();
  }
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
    live.textContent = t("panel.live.looking", "Tweakie is looking at your screen.");
  } else if (!s.busy && lastBusy) {
    live.textContent = justStopped
      ? t("panel.live.stopped", "Answer stopped.")
      : t("panel.live.ready", "Answer ready.");
    justStopped = false;
  }
  lastBusy = s.busy;
  lastError = s.error;
}

function submitQuestion(/** @type {string} */ wanted) {
  const question = wanted.trim();
  if (!state || state.busy || state.readOnly || !question) return;
  leaveHistory();
  setDetails(false);
  showDraft(null);
  submitPending = true;
  input.value = "";
  updateComposer();
  // The choice is one-shot: read it for this ask, then return to Auto for the next one.
  const screen = state.vision !== true
    ? null
    : shotChoice === "include" ? true : shotChoice === "exclude" ? false : null;
  shotChoice = "auto";
  updateShot();
  fit();
  invoke("submit", { question, screenshot: screen });
  input.focus();
}

function stopAnswer() {
  if (!state?.busy) return;
  justStopped = true;
  invoke("cancel");
}

/** An error line under the history list; role=alert announces a failed clear or refresh. */
/** @param {string} message */
function historyError(message) {
  const el = Object.assign(document.createElement("div"), {
    className: "error",
    textContent: message,
  });
  el.setAttribute("role", "alert");
  return el;
}

/** @param {string | null} [error] A failed delete, shown under the refreshed list. */
async function showHistory(error = null) {
  const refresh = ++historyRefresh;
  setDetails(false);
  showDraft(null);
  /** @type {HistoryItem[]} */
  const items = await invoke("history");
  // History was left, or another refresh started, while the list loaded.
  if (refresh !== historyRefresh) return;
  cancelClearConfirm = null;
  if (items.length === 0) {
    historyEl.replaceChildren(Object.assign(document.createElement("div"), {
      className: "muted",
      textContent: t("panel.history.empty", "No past conversations yet."),
    }));
  } else {
    const rows = items.map((item) => {
      const row = document.createElement("div");
      row.className = "past-row";
      const open = document.createElement("button");
      open.type = "button";
      open.className = "past";
      open.append(
        Object.assign(document.createElement("span"), { className: "title", textContent: item.title }),
        Object.assign(document.createElement("span"), { className: "sub", textContent: subtitle(item) }),
      );
      open.onclick = async () => {
        leaveHistory();
        shotChoice = "auto";
        await invoke("resume", { id: item.id });
        focusComposer();
      };
      const remove = document.createElement("button");
      remove.type = "button";
      remove.className = "icon past-delete";
      const label = tf(
        t("panel.history.delete-named", "Delete “{title}”"),
        { title: item.title },
      );
      remove.title = label;
      remove.setAttribute("aria-label", label);
      const icon = document.createElementNS("http://www.w3.org/2000/svg", "svg");
      icon.setAttribute("viewBox", "0 0 16 16");
      icon.setAttribute("aria-hidden", "true");
      for (const d of ["M3.5 4.5h9", "M6.5 4.5V3h3v1.5", "M5 4.5l.5 8.5h5l.5-8.5"]) {
        const path = document.createElementNS("http://www.w3.org/2000/svg", "path");
        path.setAttribute("d", d);
        icon.append(path);
      }
      remove.append(icon);
      remove.onclick = async () => {
        // A second click would delete a row that is already gone and report a false error.
        remove.disabled = true;
        try {
          const reset = await invoke("delete_conversation", { id: item.id });
          if (reset) {
            leaveHistory();
            shotChoice = "auto";
            if (state) render(state);
            focusComposer();
          } else if (showingHistory) {
            // A concurrent open-conversation delete may already have left history.
            showHistory();
          }
        } catch (error) {
          // The panel may already have left history (another delete or Escape);
          // refreshing it then would pull the user back to a list they left.
          if (showingHistory) {
            showHistory(typeof error === "string" ? error : String(error));
          }
        }
      };
      row.append(open, remove);
      return row;
    });
    const clear = Object.assign(document.createElement("button"), {
      className: "link error",
      textContent: t("panel.history.clear", "Clear history"),
    });
    clear.onclick = () => {
      // Clear history deletes every past conversation at once, so the first click asks for a
      // confirmation and focuses Cancel; only the explicit Delete all calls the backend.
      const box = Object.assign(document.createElement("div"), { className: "history-clear-confirm" });
      const warning = Object.assign(document.createElement("p"), {
        textContent: t(
          "panel.history.clear-confirm",
          "Delete all past conversations? This cannot be undone.",
        ),
      });
      warning.setAttribute("role", "alert");
      const actions = Object.assign(document.createElement("div"), { className: "action-buttons" });
      const cancel = Object.assign(document.createElement("button"), {
        type: "button",
        className: "action-btn",
        textContent: t("panel.history.clear-cancel", "Cancel"),
      });
      const confirm = Object.assign(document.createElement("button"), {
        type: "button",
        className: "action-btn danger",
        textContent: t("panel.history.clear-delete", "Delete all"),
      });
      cancelClearConfirm = () => {
        cancelClearConfirm = null;
        box.replaceWith(clear);
        clear.focus();
        fit();
      };
      cancel.onclick = cancelClearConfirm;
      confirm.onclick = async () => {
        // A second click would clear an already-empty store and report a false error.
        cancelClearConfirm = null;
        cancel.disabled = true;
        confirm.disabled = true;
        const visit = historyVisit;
        let failure = null;
        try {
          await invoke("clear_history");
        } catch (error) {
          failure = typeof error === "string" ? error : String(error);
        }
        // The user may have left history, or opened a new visit, while the store cleared.
        if (!showingHistory || visit !== historyVisit) return;
        try {
          await showHistory(failure);
        } catch (error) {
          // The clear already settled; a failed refresh of the same visit still replaces the
          // disabled box. A newer visit owns the list, so it is left alone.
          if (showingHistory && historyVisit === visit) {
            historyEl.replaceChildren(historyError(
              failure ?? (typeof error === "string" ? error : String(error)),
            ));
            fit();
          }
        }
        // Disabling the focused button drops focus to the page body; return it to the history
        // view only while the user has not moved it elsewhere in the meantime.
        if (showingHistory && document.activeElement === document.body) {
          historyEl.focus();
        }
      };
      actions.append(cancel, confirm);
      box.append(warning, actions);
      clear.replaceWith(box);
      cancel.focus();
      fit();
    };
    historyEl.replaceChildren(...rows, clear);
  }
  if (error) historyEl.append(historyError(error));
  showingHistory = true;
  if (state) render(state);
}

/** @param {HistoryItem} item */
function subtitle(item) {
  const count = tn(
    "panel.history.turns",
    item.turns,
    `${item.turns} turn`,
    `${item.turns} turns`,
  );
  if (item.updatedAt === null) return count;
  const rtf = new Intl.RelativeTimeFormat(I18N_LOCALE, { numeric: "auto" });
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
  leaveHistory();
  setDetails(false);
  showDraft(null);
  shotChoice = "auto";
  invoke("close_panel");
}

function newConversation() {
  if (state?.busy) justStopped = true;
  composing = false;
  leaveHistory();
  setDetails(false);
  showDraft(null);
  input.value = "";
  shotChoice = "auto";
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
    if (cancelClearConfirm) {
      cancelClearConfirm();
    } else if (showingHistory) {
      leaveHistory();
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
// The shortcut label is platform-specific ("⌘N" on macOS, "Ctrl+N" elsewhere); the page is the
// only place that knows which OS drew it.
$("new-btn").title = t(
  navigator.userAgent.includes("Mac OS") ? "panel.new-btn.title-mac" : "panel.new-btn.title-other",
  navigator.userAgent.includes("Mac OS") ? "New conversation (⌘N)" : "New conversation (Ctrl+N)",
);
$("new-btn").onclick = newConversation;
modeDirect.onclick = () => chooseMode("single-turn");
modeSteps.onclick = () => chooseMode("agent-loop");
shotAuto.onclick = () => chooseShot("auto");
shotInclude.onclick = () => chooseShot("include");
shotExclude.onclick = () => chooseShot("exclude");
actionConfirm.onclick = () => {
  const ticket = state?.action?.ticket;
  if (ticket == null) return;
  // The ticket is single-use in Guard; the card disables its buttons until the outcome lands.
  actionButtons.hidden = true;
  invoke("confirm_action", { ticket }).catch(() => {});
};
actionSession.onclick = () => {
  if (state?.action?.needsAuthorization !== true) return;
  actionButtons.hidden = true;
  invoke("authorize_action", { scope: "session" }).catch(() => {});
};
actionAlways.onclick = () => {
  if (state?.action?.needsAuthorization !== true) return;
  actionButtons.hidden = true;
  invoke("authorize_action", { scope: "always" }).catch(() => {});
};
actionDismiss.onclick = () => {
  if (state?.action == null || state.action.outcome != null) return;
  actionButtons.hidden = true;
  invoke("dismiss_action").catch(() => {});
};
actionsBtn.onclick = () => {
  const stopped = state?.actionsStopped === true;
  // The command emits a fresh panel state, which switches the button to its next action.
  invoke("set_action_estop", { stopped: !stopped }).catch(() => {});
};
draftCopy.onclick = async () => {
  if (!openedDraft) return;
  // Disabling the focused button moves focus to the document body; remember it so a keyboard
  // user comes back to the card instead of the top of the page.
  const hadFocus = document.activeElement === draftCopy;
  draftCopy.disabled = true;
  try {
    // Only the body leaves this page; the commentary and metadata stay on the card.
    await invoke("copy_draft", { text: openedDraft.body });
    draftCopy.textContent = t("panel.draft.copied", "Copied");
    draftStatus.textContent = t("panel.draft.copied-note", "The draft body is on your clipboard.");
    draftStatus.className = "draft-status done";
  } catch (error) {
    const message = typeof error === "string" ? error : String(error);
    draftCopy.textContent = t("panel.draft.copy", "Copy text");
    draftStatus.textContent = tf(t("panel.draft.copy-failed", "Could not copy: {error}"), { error: message });
    draftStatus.className = "draft-status warn";
  } finally {
    draftCopy.disabled = false;
    if (hadFocus && openedDraft) draftCopy.focus();
    fit();
  }
};
draftDismiss.onclick = () => {
  showDraft(null);
  focusComposer();
};
$("history-btn").onclick = () => {
  if (showingHistory) {
    leaveHistory();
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

listen("panel-state", (/** @type {{ payload: PanelState }} */ e) => {
  // A fresh state answers the last refusal, or supersedes it with the stored truth.
  modeError = null;
  render(e.payload);
});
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

listen("panel-opened", (/** @type {{ payload: { prefill?: string | null, draft?: DraftCard | null, side?: string } | null }} */ e) => {
  const opened = e.payload ?? {};
  composing = false;
  leaveHistory();
  setDetails(false);
  input.value = typeof opened.prefill === "string" ? opened.prefill : "";
  setSide(opened.side);
  playEntry();
  justStopped = false;
  lastBusy = false;
  lastError = null;
  modeError = null;
  shotChoice = "auto";
  live.textContent = "";
  // `panel-state` is emitted before this event; re-render so a history view from the previous
  // open cannot survive into the new conversation.
  showDraft(opened.draft ?? null);
  if (state) render(state);
  else {
    updateComposer();
    fit();
  }
  if (openedDraft) draftCopy.focus();
  else focusComposer();
});
// A policy or proactive change has dropped the draft this card came from. The card may show
// text captured under rules that no longer hold, so it is closed even though the backend no
// longer holds the text.
listen("draft-revoked", () => {
  if (!openedDraft) return;
  showDraft(null);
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
