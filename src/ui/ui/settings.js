// @ts-check
// "Connect your agent", model endpoint, permission checklist and shortcut. Port of SettingsView.swift.
// The window has four pages (Model, Access, Activity, Shortcut) sharing one document: the rail only
// toggles which page is shown, so every control keeps working while it is off screen.

/** @type {any} */
const TAURI = /** @type {any} */ (window).__TAURI__;
const { invoke } = TAURI.core;
const { listen } = TAURI.event;

/**
 * @typedef {{ id: string, title: string }} Choice
 * @typedef {{ id: string, label: string, granted: boolean | null }} PermissionRow
 * @typedef {{ id: string, label: string }} AllowedApp
 * @typedef {{ apps: AllowedApp[], staleApps: string[] }} AllowedAppsState
 * @typedef {{ id: string, label: string, windows: number | null }} RunningApp
 * @typedef {{ id: string, label: string, windows: number | null, running: boolean }} AppAccessRow
 * @typedef {{ agent: string, agents: Choice[], provider: string | null,
 *   baseUrl: string | null, model: string | null, supportsImages: boolean,
 *   apiKeySaved: boolean, keyFromEnv: boolean, secretNote: string | null, hotkey: string, hotkeys: Choice[],
 *   hotkeyNote: string | null, recordActivity: boolean, recordSupported: boolean,
 *   allowedApps: AllowedApp[], staleApps: string[], permissions: PermissionRow[],
 *   platform: string, rulesNote: string | null, proactive: ProactiveSettings,
 *   usageRules: UsageRules }} SettingsState
 * @typedef {{ enabled: boolean, lookEverySecs: number, bodyChars: number,
 *   dialogueBodyChars: number, textSpanChars: number, textSpanKeep: number,
 *   textSpanSettleSecs: number, digestSpanChars: number, digestSpansPerCall: number,
 *   historyLooks: number, maxCallsPerHour: number, maxBubblesPerDay: number,
 *   dedupTopicMins: number, maxTokensPerHour: number, textFloor: number,
 *   imageConsent: string, tokensPerCall: number, looksPerHour: number,
 *   estimatedTokensPerHour: number, cappedTokensPerHour: number }} ProactiveSettings
 * @typedef {{ persist: boolean, retainDays: number, detailKeep: number, showCost: boolean,
 *   pricePerMInput: number | null, pricePerMOutput: number | null }} UsageRules
 * @typedef {{ calls: number, inputTokens: number, outputTokens: number, cachedTokens: number,
 *   images: number, spoke: number, silent: number, errors: number, overBudget: number }} UsageTotals
 * @typedef {{ dialogue: UsageTotals, proactive: UsageTotals }} UsageSides
 * @typedef {{ at: number, mode: string, trigger: string, outcome: string,
 *   inputTokens: number, outputTokens: number, images: number, bodyChars: number,
 *   latencyMs: number }} UsageCall
 * @typedef {{ today: UsageSides, week: UsageSides, recent: UsageCall[], hourCalls: number,
 *   hourTokens: number, persisted: boolean, issues: string[] }} UsageView
 */

const $ = (/** @type {string} */ id) => /** @type {HTMLElement} */ (document.getElementById(id));
/** @param {string} page */
const $nav = (page) => /** @type {HTMLElement} */ (document.querySelector(`.nav-item[data-page="${page}"]`));
const agentSelect = /** @type {HTMLSelectElement} */ ($("agent"));
const hotkeySelect = /** @type {HTMLSelectElement} */ ($("hotkey"));
const recordActivity = /** @type {HTMLInputElement} */ ($("record-activity"));
const appFilter = /** @type {HTMLInputElement} */ ($("app-filter"));
/** @type {AllowedApp[]} */
let allowedApps = [];
/** @type {string[]} */
let staleApps = [];
/** @type {RunningApp[]} */
let runningApps = [];
let runningAppsKnown = false;
/** A save is in flight: all switches stay disabled so a stale list cannot overwrite it. */
let savingAllowedApps = false;
const baseUrl = /** @type {HTMLInputElement} */ ($("base-url"));
const modelInput = /** @type {HTMLInputElement} */ ($("model"));
const supportsImages = /** @type {HTMLInputElement} */ ($("supports-images"));
const apiKey = /** @type {HTMLInputElement} */ ($("api-key"));
const testButton = /** @type {HTMLButtonElement} */ ($("connection-test"));
/** @type {boolean} */
let keySaved = false;
/** The usage rules the money line reads. Refreshed with every settings state. */
/** @type {UsageRules} */
let usageRules = {
  persist: true,
  retainDays: 30,
  detailKeep: 200,
  showCost: true,
  pricePerMInput: null,
  pricePerMOutput: null,
};

/* ---- Pages ---------------------------------------------------------------- */

/** @type {string} */
let currentPage = "model";

/** @param {string} page @param {boolean} [focusTitle] */
function showPage(page, focusTitle = false) {
  // A page whose rail item is hidden (no recorder, so no Activity) is not reachable.
  const target = $nav(page);
  if (!target || target.hidden) page = "model";
  currentPage = page;
  for (const nav of document.querySelectorAll(".nav-item")) {
    const active = /** @type {HTMLElement} */ (nav).dataset.page === page;
    if (active) nav.setAttribute("aria-current", "page");
    else nav.removeAttribute("aria-current");
  }
  for (const section of document.querySelectorAll(".page")) {
    /** @type {HTMLElement} */ (section).hidden = section.id !== `page-${page}`;
  }
  if (focusTitle) {
    const title = /** @type {HTMLElement | null} */ (
      document.querySelector(`#page-${page} h1`)
    );
    title?.focus();
  }
  // Counts move while the window stays open, so the page reads them whenever it is shown.
  if (page === "usage") loadUsage();
}

for (const nav of document.querySelectorAll(".nav-item")) {
  /** @type {HTMLElement} */ (nav).addEventListener("click", () => {
    showPage(/** @type {HTMLElement} */ (nav).dataset.page ?? "model", true);
  });
}

/** @param {string} page @param {boolean} show */
function flagPage(page, show) {
  const nav = $nav(page);
  if (!nav) return;
  const flag = /** @type {HTMLElement | null} */ (nav.querySelector(".nav-flag"));
  if (flag) flag.hidden = !show;
  // The dot is decorative; carry the same state in the rail item's accessible name.
  const name = nav.title || page;
  nav.setAttribute("aria-label", show ? `${name}, needs attention` : name);
}

/* ---- Status --------------------------------------------------------------- */

/** @param {string} id @param {string} text @param {"muted" | "ok" | "warn" | "error"} [kind] */
function showStatus(id, text, kind = "muted") {
  const element = $(id);
  element.className = kind === "muted" ? "status" : `status ${kind}`;
  element.textContent = text;
}

/** @param {HTMLSelectElement} select @param {Choice[]} choices @param {string} value */
function fill(select, choices, value) {
  select.replaceChildren(...choices.map((c) => new Option(c.title, c.id, false, c.id === value)));
}

/** @param {string} agent */
function isApiAgent(agent) {
  return agent === "anthropic-api" || agent === "openai-compatible" || agent === "claude-code-api-key";
}

/* ---- Model ---------------------------------------------------------------- */

/** @param {SettingsState} s */
function fillModelFields(s) {
  const openai = s.agent === "openai-compatible";
  const claudeCode = s.agent === "claude-code-api-key";
  baseUrl.value = s.baseUrl ?? "";
  modelInput.value = s.model ?? "";
  supportsImages.checked = s.supportsImages;
  // Claude Code always sends the screenshot; the CLI has no text-only switch.
  $("supports-images-row").hidden = claudeCode;

  baseUrl.placeholder = openai ? "https://api.example.com/v1" : "https://api.anthropic.com";
  modelInput.placeholder = openai ? "e.g. deepseek-chat" : claudeCode ? "Claude Code's default" : "claude-opus-5-5";
  $("base-url-hint").textContent = openai
    ? "The API root, usually ending in /v1. Blank uses https://api.openai.com/v1. Use https:// unless the endpoint is on this machine."
    : claudeCode
      ? "Claude Code's ANTHROPIC_BASE_URL. Blank uses https://api.anthropic.com."
      : "Blank uses https://api.anthropic.com. Use https:// unless the endpoint is on this machine.";
  apiKey.placeholder = openai ? "API key (optional for local endpoints)" : claudeCode ? "API key or auth token" : "Anthropic API key";
  $("api-key-hint").textContent = claudeCode
    ? "Kept in the OS credential store, passed only to the Claude Code CLI that Tweakie starts."
    : `Kept in the OS credential store. ${openai ? "OPENAI_API_KEY" : "ANTHROPIC_API_KEY"} is used only when no key is saved here.`;
}

/** @param {SettingsState} s */
function renderSecretStatus(s) {
  if (s.secretNote) {
    showStatus(
      "api-status",
      s.agent === "claude-code-api-key"
        ? `Secure storage unavailable (${s.secretNote}), so no key can be saved.`
        : `Secure storage unavailable (${s.secretNote}). Set ${s.agent === "openai-compatible" ? "OPENAI_API_KEY" : "ANTHROPIC_API_KEY"} before launching instead.`,
      "warn",
    );
  } else if (s.apiKeySaved) {
    showStatus("api-status", "A key is saved in secure storage. The field stays empty for safety.", "ok");
  } else if (s.keyFromEnv) {
    const name = s.agent === "openai-compatible" ? "OPENAI_API_KEY" : "ANTHROPIC_API_KEY / ANTHROPIC_AUTH_TOKEN";
    showStatus("api-status", `Using ${name} from the environment. Save a key here to stop depending on the shell.`, "muted");
  } else if (s.agent === "openai-compatible") {
    showStatus("api-status", "No key saved (fine for a local endpoint).", "muted");
  } else {
    showStatus("api-status", "No key saved yet.", "warn");
  }
}

/** @param {SettingsState} s */
function providerNote(s) {
  if (s.provider) return `Ready: ${s.provider}`;
  if (s.agent === "claude-code") return "Claude Code is not available.";
  if (s.agent === "claude-code-api-key") {
    return s.apiKeySaved
      ? "Claude Code CLI not found. Install it from claude.com/claude-code."
      : "Enter the API key, then click Save key.";
  }
  if (s.agent === "anthropic-api" && !s.apiKeySaved && !s.keyFromEnv) {
    return "Anthropic API needs an API key. Enter it below and click Save key.";
  }
  if (!s.baseUrl) return "Enter the base URL and click Save model.";
  if (!s.model) return "Enter the model id and click Save model.";
  return "Not connected yet. Check the base URL and model, then click Save model.";
}

async function refresh() {
  /** @type {SettingsState} */
  const s = await invoke("settings_state");
  fill(agentSelect, s.agents, s.agent);
  fill(hotkeySelect, s.hotkeys, s.hotkey);
  recordActivity.checked = s.recordActivity;
  fillProactive(s.proactive);
  fillUsageRules(s.usageRules);
  if (!savingAllowedApps) {
    allowedApps = s.allowedApps;
    staleApps = s.staleApps;
    renderAllowedApps();
  }
  // The screen-access prompt is macOS's; other platforms don't ask.
  const mac = s.platform === "macOS";
  $("record-mac").hidden = !mac;
  $("record-prompt").hidden = !(mac && s.recordActivity);
  // Without a recorder there is nothing to remember, so the Activity page is not offered.
  $nav("activity").hidden = !s.recordSupported;
  if (!s.recordSupported && currentPage === "activity") showPage("model");
  $("claude-code").hidden = s.agent !== "claude-code";
  $("api").hidden = !isApiAgent(s.agent);
  keySaved = s.apiKeySaved;
  if (isApiAgent(s.agent)) {
    fillModelFields(s);
    renderSecretStatus(s);
  }

  const provider = $("provider");
  provider.className = s.provider ? "callout ok" : "callout warn";
  provider.textContent = providerNote(s);
  // The rail flags the pages that still need a decision; settled pages stay bare.
  flagPage("model", !s.provider);

  const note = $("hotkey-note");
  note.hidden = !s.hotkeyNote;
  note.textContent = s.hotkeyNote ? `${s.hotkeyNote}. Use the tray menu, or pick a different shortcut.` : "";
  flagPage("shortcut", !!s.hotkeyNote);

  renderPermissions(s);
  renderAccessPill(s);
  // A rules file that exists but was ignored leaves the defaults (and no Visual list) in
  // effect; say so rather than letting the fallback be silent.
  const rulesNote = $("rules-note");
  rulesNote.hidden = !s.rulesNote;
  rulesNote.textContent = s.rulesNote ?? "";
  if (currentPage === "usage") loadUsage();
}

/* ---- Access --------------------------------------------------------------- */

/** @param {SettingsState} s */
function renderAccessPill(s) {
  const pill = $("access-pill");
  const total = s.permissions.length;
  const granted = s.permissions.filter((p) => p.granted === true).length;
  const missing = total - granted;
  if (total === 0) {
    pill.className = "pill";
    pill.textContent = "No permissions reported";
  } else if (missing === 0) {
    pill.className = "pill ok";
    pill.textContent = "All granted";
  } else {
    pill.className = "pill warn";
    pill.textContent = `${granted} of ${total} granted`;
  }
  flagPage("access", missing > 0);
}

/** @param {SettingsState} s */
function renderPermissions(s) {
  const list = $("permissions");
  if (s.permissions.length === 0) {
    list.replaceChildren(Object.assign(document.createElement("div"), {
      className: "row status",
      textContent: `The ${s.platform} driver doesn't report permissions yet.`,
    }));
    return;
  }
  list.replaceChildren(...s.permissions.map((p) => {
    const row = document.createElement("div");
    row.className = "row";
    const mark = p.granted === true ? "✓" : p.granted === false ? "!" : "?";
    const icon = Object.assign(document.createElement("span"), {
      textContent: mark,
      className: p.granted ? "mark ok" : "mark warn",
    });
    row.append(icon, Object.assign(document.createElement("span"), { className: "row-text", textContent: p.label }));
    if (p.granted !== true) {
      const grant = Object.assign(document.createElement("button"), { textContent: "Grant…", className: "btn" });
      grant.onclick = () => invoke("request_permission", { id: p.id }).catch(alert);
      row.append(grant);
    }
    return row;
  }));
}

/** @param {string} id */
function appKey(id) {
  return id.trim().toLowerCase();
}

/** @returns {AppAccessRow[]} */
function appAccessRows() {
  /** @type {Map<string, AppAccessRow>} */
  const rows = new Map();
  for (const app of runningApps) {
    rows.set(appKey(app.id), { ...app, running: true });
  }
  for (const app of allowedApps) {
    const key = appKey(app.id);
    if (!rows.has(key)) rows.set(key, { ...app, windows: null, running: false });
  }
  return [...rows.values()].sort((a, b) =>
    a.label.localeCompare(b.label) || a.id.localeCompare(b.id));
}

/** @param {AppAccessRow} app */
function appStatus(app) {
  return app.running
    ? app.windows == null ? "" : `${app.windows} window${app.windows === 1 ? "" : "s"}`
    : runningAppsKnown ? "Not running" : "Running status unavailable";
}

function renderAllowedApps() {
  const allowed = new Set(allowedApps.map((app) => appKey(app.id)));
  const stale = new Set(staleApps.map(appKey));
  const all = appAccessRows();
  // No apps to sift: hide the filter and drop a stale needle. It cannot be cleared while the
  // row is hidden, and it would silently hide apps that appear on the next Refresh.
  const filterRow = $("app-filter-row");
  filterRow.hidden = all.length === 0;
  if (filterRow.hidden) appFilter.value = "";
  const needle = appFilter.value.trim().toLowerCase();
  const filtering = needle !== "";
  const rows = filtering
    ? all.filter((app) => app.label.toLowerCase().includes(needle) || app.id.toLowerCase().includes(needle))
    : all;
  const list = $("allowed-apps");
  const count = $("app-count");
  /** @type {HTMLButtonElement} */ ($("app-refresh")).disabled = savingAllowedApps;
  count.textContent = filtering
    ? `${rows.length} of ${all.length}`
    : all.length === 1 ? "1 app" : `${all.length} apps`;
  if (rows.length === 0) {
    list.replaceChildren(Object.assign(document.createElement("div"), {
      className: "row status",
      textContent: all.length === 0
        ? "No running apps to show. Open an app, then click Refresh."
        : `No app matches “${appFilter.value.trim()}”.`,
    }));
    return;
  }
  list.replaceChildren(...rows.map((app) => {
    const row = document.createElement("label");
    row.className = "row";
    const text = document.createElement("span");
    text.className = "row-text";
    text.append(Object.assign(document.createElement("span"), {
      className: "row-title",
      textContent: app.label,
    }));
    const status = appStatus(app);
    const detail = [status, app.id].filter(Boolean).join(" · ");
    text.append(Object.assign(document.createElement("span"), {
      className: "row-desc",
      textContent: detail,
    }));
    if (stale.has(appKey(app.id))) {
      text.append(Object.assign(document.createElement("span"), {
        className: "status warn",
        textContent: "This path no longer exists. Turn access off, then enable the app's new path if it reappears.",
      }));
    }
    const toggle = document.createElement("input");
    toggle.type = "checkbox";
    toggle.className = "switch";
    toggle.setAttribute("role", "switch");
    toggle.setAttribute("aria-label", `Allow Tweakie to look at ${app.label}`);
    toggle.checked = allowed.has(appKey(app.id));
    toggle.disabled = savingAllowedApps;
    toggle.onchange = () => saveAppAccess(app, toggle.checked);
    row.append(text, toggle);
    return row;
  }));
}

async function loadRunningApps() {
  const note = $("allowed-app-note");
  note.className = "status";
  note.textContent = "Loading running apps…";
  try {
    runningApps = await invoke("running_apps");
    runningAppsKnown = true;
    note.textContent = "";
  } catch (e) {
    runningApps = [];
    runningAppsKnown = false;
    note.className = "status warn";
    note.textContent = `Could not list running apps: ${e}. Saved permissions are unchanged.`;
  }
  renderAllowedApps();
}

/** @param {AppAccessRow} app @param {boolean} allow */
async function saveAppAccess(app, allow) {
  if (savingAllowedApps) return;
  const previous = allowedApps;
  const kept = allowedApps.filter((entry) => appKey(entry.id) !== appKey(app.id));
  allowedApps = allow ? [...kept, { id: app.id, label: app.label }] : kept;
  savingAllowedApps = true;
  const note = $("allowed-app-note");
  note.className = "status";
  note.textContent = "";
  renderAllowedApps();
  try {
    /** @type {AllowedAppsState} */
    const saved = await invoke("set_allowed_apps", { apps: allowedApps });
    allowedApps = saved.apps;
    staleApps = saved.staleApps;
  } catch (e) {
    allowedApps = previous;
    note.className = "status warn";
    note.textContent = String(e);
  } finally {
    savingAllowedApps = false;
    renderAllowedApps();
  }
}

/* ---- Proactive ------------------------------------------------------------ */

/** DOM id ↔ field name of `ProactiveSettings`, in the order the page shows them. */
const PROACTIVE_FIELDS = [
  ["p-look-every", "lookEverySecs"],
  ["p-body-chars", "bodyChars"],
  ["p-dialogue-body", "dialogueBodyChars"],
  ["p-text-floor", "textFloor"],
  ["p-span-chars", "textSpanChars"],
  ["p-span-keep", "textSpanKeep"],
  ["p-span-settle", "textSpanSettleSecs"],
  ["p-digest-chars", "digestSpanChars"],
  ["p-digest-spans", "digestSpansPerCall"],
  ["p-history", "historyLooks"],
  ["p-calls", "maxCallsPerHour"],
  ["p-bubbles", "maxBubblesPerDay"],
  ["p-dedup", "dedupTopicMins"],
  ["p-max-tokens", "maxTokensPerHour"],
];

/** @param {string} id */
function fieldNumber(id) {
  return Number(/** @type {HTMLInputElement} */ ($(id)).value) || 0;
}

/** @param {ProactiveSettings} p */
function fillProactive(p) {
  /** @type {HTMLInputElement} */ ($("p-enabled")).checked = p.enabled;
  for (const [id, key] of PROACTIVE_FIELDS) {
    /** @type {any} */ (/** @type {HTMLInputElement} */ ($(id))).value = String(p[key]);
  }
  /** @type {HTMLSelectElement} */ ($("p-image-consent")).value = p.imageConsent;
  renderProactiveCost(p);
}

/**
 * The §4.2 estimate, shown while the fields change so the user is not tuning blind. With a
 * server view it uses the server's numbers; on input it mirrors the same formula.
 * @param {ProactiveSettings | null} view
 */
function renderProactiveCost(view) {
  let perCall;
  let looks;
  let capped;
  if (view) {
    perCall = view.tokensPerCall;
    looks = view.looksPerHour;
    capped = view.cappedTokensPerHour;
  } else {
    perCall =
      150 +
      40 +
      250 +
      fieldNumber("p-body-chars") +
      fieldNumber("p-digest-spans") * fieldNumber("p-digest-chars") +
      60 +
      33 * fieldNumber("p-history") +
      60;
    const every = fieldNumber("p-look-every");
    looks = every > 0 ? Math.ceil(3600 / every) : 0;
    capped = fieldNumber("p-calls") * perCall;
  }
  const bubbles = fieldNumber("p-bubbles");
  $("proactive-cost").textContent =
    `≈ ${formatTokens(looks * perCall)} tokens/hour (${looks} look${looks === 1 ? "" : "s"} × ${formatTokens(perCall)})` +
    ` · capped at ${formatTokens(capped)}/hour` +
    ` · up to ${bubbles} bubble${bubbles === 1 ? "" : "s"}/day`;
}

function proactiveInputFromForm() {
  /** @type {any} */
  const input = {
    enabled: /** @type {HTMLInputElement} */ ($("p-enabled")).checked,
    imageConsent: /** @type {HTMLSelectElement} */ ($("p-image-consent")).value,
  };
  for (const [id, key] of PROACTIVE_FIELDS) input[key] = fieldNumber(id);
  return input;
}

/* ---- Usage ---------------------------------------------------------------- */

const USAGE_TRIGGERS = {
  hotkey: "ask",
  dwell: "dwell",
  baseline: "scheduled",
  "switch-burst": "switch burst",
  "content-changed": "content changed",
  "idle-return": "back from idle",
};
const USAGE_OUTCOMES = {
  spoke: "spoke",
  silent: "silent",
  error: "error",
  "over-budget": "over budget",
};

/** @param {number} n */
function formatTokens(n) {
  if (n < 1000) return String(n);
  if (n < 1_000_000) return `${(n / 1000).toFixed(n < 10_000 ? 1 : 0)}k`;
  return `${(n / 1_000_000).toFixed(1)}M`;
}

/** Local midnight, as unix seconds; only the page knows the time zone. */
function startOfToday() {
  const d = new Date();
  d.setHours(0, 0, 0, 0);
  return Math.floor(d.getTime() / 1000);
}

/** Local midnight on Monday of this week, as unix seconds. */
function startOfWeek() {
  const d = new Date();
  d.setHours(0, 0, 0, 0);
  d.setDate(d.getDate() - ((d.getDay() + 6) % 7));
  return Math.floor(d.getTime() / 1000);
}

/**
 * One mode's line for a period. Counts only, so it can say how much but never what.
 * @param {UsageTotals} t @param {"dialogue" | "proactive"} kind
 */
function usageSide(t, kind) {
  if (t.calls === 0) return "No calls.";
  const parts = [
    `${t.calls} ${t.calls === 1 ? "call" : "calls"}`,
    `${formatTokens(t.inputTokens + t.outputTokens)} tokens`,
  ];
  if (kind === "proactive") {
    parts.push(t.spoke === 1 ? "1 bubble" : `${t.spoke} bubbles`);
  }
  if (t.silent) parts.push(`${t.silent} silent`);
  if (t.images) parts.push(t.images === 1 ? "1 image" : `${t.images} images`);
  if (t.errors) parts.push(`${t.errors} failed`);
  if (t.overBudget) parts.push(`${t.overBudget} over budget`);
  const cost = usageCost(t);
  if (cost != null) parts.push(`≈ $${cost.toFixed(2)}`);
  return parts.join(" · ");
}

/** @param {UsageTotals} t */
function usageCost(t) {
  if (!usageRules.showCost) return null;
  const input = usageRules.pricePerMInput;
  const output = usageRules.pricePerMOutput;
  if (input == null && output == null) return null;
  const cost = (t.inputTokens / 1e6) * (input ?? 0) + (t.outputTokens / 1e6) * (output ?? 0);
  return cost > 0 ? cost : null;
}

/** @param {UsageRules} u */
function fillUsageRules(u) {
  usageRules = u;
  /** @type {HTMLInputElement} */ ($("u-persist")).checked = u.persist;
  /** @type {HTMLInputElement} */ ($("u-show-cost")).checked = u.showCost;
  /** @type {HTMLInputElement} */ ($("u-price-in")).value =
    u.pricePerMInput == null ? "" : String(u.pricePerMInput);
  /** @type {HTMLInputElement} */ ($("u-price-out")).value =
    u.pricePerMOutput == null ? "" : String(u.pricePerMOutput);
  /** @type {HTMLInputElement} */ ($("u-retain")).value = String(u.retainDays);
  /** @type {HTMLInputElement} */ ($("u-detail")).value = String(u.detailKeep);
}

function usageRuleInputFromForm() {
  /** @param {string} id */
  const price = (id) => {
    const raw = /** @type {HTMLInputElement} */ ($(id)).value.trim();
    if (raw === "") return null;
    const value = Number(raw);
    return Number.isFinite(value) ? value : null;
  };
  return {
    persist: /** @type {HTMLInputElement} */ ($("u-persist")).checked,
    showCost: /** @type {HTMLInputElement} */ ($("u-show-cost")).checked,
    pricePerMInput: price("u-price-in"),
    pricePerMOutput: price("u-price-out"),
    retainDays: fieldNumber("u-retain"),
    detailKeep: fieldNumber("u-detail"),
  };
}

/** @param {string} title @param {string} text */
function usageRow(title, text) {
  const row = document.createElement("div");
  row.className = "row";
  const body = document.createElement("span");
  body.className = "row-text";
  body.append(
    Object.assign(document.createElement("span"), { className: "row-title", textContent: title }),
    Object.assign(document.createElement("span"), { className: "row-desc", textContent: text }),
  );
  row.append(body);
  return row;
}

/** @param {string} id @param {UsageSides} sides */
function renderUsageList(id, sides) {
  $(id).replaceChildren(
    usageRow("Ask", usageSide(sides.dialogue, "dialogue")),
    usageRow("Proactive", usageSide(sides.proactive, "proactive")),
  );
}

/** @param {UsageCall} call */
function usageRecentRow(call) {
  const when = new Date(call.at * 1000).toLocaleTimeString([], {
    hour: "2-digit",
    minute: "2-digit",
  });
  const title = [
    when,
    call.mode === "proactive" ? "Proactive" : "Ask",
    USAGE_TRIGGERS[call.trigger] ?? call.trigger,
    `→ ${USAGE_OUTCOMES[call.outcome] ?? call.outcome}`,
  ].join(" · ");
  const detail = [`${formatTokens(call.inputTokens)} in / ${formatTokens(call.outputTokens)} out`];
  if (call.images) detail.push(call.images === 1 ? "1 image" : `${call.images} images`);
  detail.push(`${(call.latencyMs / 1000).toFixed(1)} s`);
  return usageRow(title, detail.join(" · "));
}

/** @param {UsageView} view */
function renderUsage(view) {
  renderUsageList("usage-today", view.today);
  renderUsageList("usage-week", view.week);
  const hour = $("usage-hour");
  hour.className = "pill";
  hour.textContent =
    view.hourCalls === 0 ? "This hour: no calls" : `This hour: ${formatTokens(view.hourTokens)} tokens`;

  const recent = $("usage-recent");
  if (view.recent.length === 0) {
    recent.replaceChildren(Object.assign(document.createElement("div"), {
      className: "row status",
      textContent: "No calls this run.",
    }));
  } else {
    recent.replaceChildren(...view.recent.slice(0, 50).map(usageRecentRow));
  }

  const storage = $("usage-storage");
  const notes = [];
  if (!view.persisted) {
    notes.push("Hourly totals could not be saved, so the hourly budget restarts with Tweakie.");
  }
  notes.push(...view.issues);
  storage.className = notes.length ? "status warn" : "status";
  storage.textContent = notes.join(" ");
}

async function loadUsage() {
  const status = $("usage-status");
  try {
    /** @type {UsageView} */
    const view = await invoke("usage_state", {
      todayStart: startOfToday(),
      weekStart: startOfWeek(),
    });
    renderUsage(view);
    status.className = "status";
    status.textContent = "";
  } catch (e) {
    status.className = "status warn";
    status.textContent = `Could not read usage: ${e}`;
  }
}

async function checkClaudeCode() {
  $("cc-status").textContent = "Checking…";
  $("cc-status").textContent = await invoke("claude_code_status");
}

/* ---- Wiring --------------------------------------------------------------- */

agentSelect.onchange = async () => {
  apiKey.value = "";
  try {
    await invoke("set_agent", { agent: agentSelect.value });
  } catch (e) {
    showStatus("model-status", String(e), "error");
    return;
  }
  await refresh();
  showStatus("model-status", "", "muted");
  showStatus("connection-status", "", "muted");
  testButton.disabled = false;
  if (agentSelect.value === "claude-code") checkClaudeCode();
};

recordActivity.onchange = async () => {
  await invoke("set_record_activity", { enabled: recordActivity.checked }).catch(alert);
  refresh();
};

$("app-refresh").onclick = () => loadRunningApps();

hotkeySelect.onchange = async () => {
  await invoke("set_hotkey", { hotkey: hotkeySelect.value }).catch(alert);
  refresh();
};

$("model-save").onclick = async () => {
  try {
    await invoke("save_model", {
      baseUrl: baseUrl.value.trim(),
      model: modelInput.value.trim(),
      supportsImages: supportsImages.checked,
    });
    await refresh();
    showStatus("model-status", "Model settings saved.", "ok");
  } catch (e) {
    showStatus("model-status", String(e), "error");
  }
};

$("connection-test").onclick = async () => {
  testButton.disabled = true;
  showStatus("connection-status", "Testing…", "muted");
  try {
    const enteredKey = apiKey.value.trim();
    const result = await invoke("test_connection", {
      baseUrl: baseUrl.value.trim(),
      model: modelInput.value.trim(),
      supportsImages: supportsImages.checked,
      apiKey: enteredKey || null,
    });
    const keep = enteredKey && !keySaved ? " Click “Save key” to keep this key." : "";
    showStatus("connection-status", `✓ ${result}${keep}`, "ok");
  } catch (e) {
    showStatus("connection-status", String(e), "error");
  } finally {
    testButton.disabled = false;
  }
};

$("api-save").onclick = async () => {
  const key = apiKey.value.trim();
  if (!key) {
    showStatus("api-status", "Enter a key first.", "error");
    return;
  }
  try {
    await invoke("save_api_key", { key });
    apiKey.value = "";
    await refresh();
    showStatus("api-status", "Key saved in secure storage.", "ok");
  } catch (e) {
    showStatus("api-status", String(e), "error");
  }
};

apiKey.addEventListener("keydown", (e) => {
  if (e.key === "Enter") {
    e.preventDefault();
    $("api-save").click();
  }
});

for (const input of [baseUrl, modelInput]) {
  input.addEventListener("keydown", (e) => {
    if (e.key === "Enter") {
      e.preventDefault();
      $("model-save").click();
    }
  });
}

appFilter.addEventListener("input", () => renderAllowedApps());
appFilter.addEventListener("keydown", (e) => {
  if (e.key === "Escape" && appFilter.value) {
    e.preventDefault();
    appFilter.value = "";
    renderAllowedApps();
  }
});

$("cc-recheck").onclick = checkClaudeCode;
$("perm-recheck").onclick = refresh;

$("proactive-save").onclick = async () => {
  const status = $("proactive-status");
  status.className = "status";
  status.textContent = "Saving…";
  try {
    /** @type {ProactiveSettings} */
    const view = await invoke("save_proactive_rules", { input: proactiveInputFromForm() });
    fillProactive(view);
    status.className = "status ok";
    status.textContent = "Proactive settings saved and in effect.";
  } catch (e) {
    status.className = "status error";
    status.textContent = String(e);
  }
};

$("p-enabled").onchange = async () => {
  const status = $("proactive-status");
  try {
    await invoke("set_proactive_enabled", {
      enabled: /** @type {HTMLInputElement} */ ($("p-enabled")).checked,
    });
    status.className = "status ok";
    status.textContent = /** @type {HTMLInputElement} */ ($("p-enabled")).checked
      ? "Proactive looks are on."
      : "Proactive looks are off.";
  } catch (e) {
    const toggle = /** @type {HTMLInputElement} */ ($("p-enabled"));
    toggle.checked = !toggle.checked;
    status.className = "status error";
    status.textContent = String(e);
  }
};

for (const [id] of PROACTIVE_FIELDS) {
  $(id).addEventListener("input", () => renderProactiveCost(null));
}

$("usage-rules-save").onclick = async () => {
  const status = $("usage-rules-status");
  status.className = "status";
  status.textContent = "Saving…";
  try {
    /** @type {UsageRules} */
    const saved = await invoke("save_usage_rules", { input: usageRuleInputFromForm() });
    fillUsageRules(saved);
    await loadUsage();
    status.className = "status ok";
    status.textContent =
      "Usage settings saved. Keeping totals on disk takes effect from the next launch.";
  } catch (e) {
    status.className = "status error";
    status.textContent = String(e);
  }
};

$("usage-refresh").onclick = () => loadUsage();
$("usage-clear").onclick = async () => {
  if (!confirm("Delete all usage records? The hourly budget starts from zero.")) return;
  const status = $("usage-status");
  try {
    /** @type {string[]} */
    const issues = await invoke("clear_usage");
    await loadUsage();
    status.className = issues.length ? "status warn" : "status ok";
    status.textContent = issues.length
      ? `Cleared, but the store reported: ${issues.join(" ")}`
      : "Usage records cleared.";
  } catch (e) {
    status.className = "status error";
    status.textContent = String(e);
  }
};
// The tray toggles recording too; keep the switch in step with it.
listen("recording-changed", () => refresh());

// A window opened for one flow (the macOS recording notice) arrives as settings.html#activity;
// an unknown id falls back to Model inside showPage.
showPage(location.hash.replace(/^#/, "") || "model");
refresh().then(() => {
  if (agentSelect.value === "claude-code") checkClaudeCode();
  loadRunningApps();
});
