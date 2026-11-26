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
 * @typedef {{ language: string, activeLanguage: string, systemLanguage: string,
 *   agent: string, agents: Choice[], provider: string | null,
 *   baseUrl: string | null, model: string | null, supportsImages: boolean,
 *   apiKeySaved: boolean, keyFromEnv: boolean, secretNote: string | null, hotkey: string, hotkeys: Choice[],
 *   hotkeyNote: string | null, recordActivity: boolean, rememberText: boolean,
 *   eventRetentionSecs: number, recordSupported: boolean,
 *   allowedApps: AllowedApp[], staleApps: string[], permissions: PermissionRow[],
 *   platform: string, rulesNote: string | null, proactive: ProactiveSettings,
 *   proactiveConsent: string, usageRules: UsageRules, rulesChangedOnDisk: boolean }} SettingsState
 * @typedef {{ enabled: boolean, lookEverySecs: number, bodyChars: number,
 *   dialogueBodyChars: number, textSpanChars: number, textSpanKeep: number,
 *   textSpanSettleSecs: number, digestSpanChars: number, digestSpansPerCall: number,
 *   historyLooks: number, maxCallsPerHour: number, maxBubblesPerDay: number,
 *   dedupTopicMins: number, maxTokensPerHour: number, textFloor: number,
 *   imageConsent: string, dwellFirstMins: number, dwellSecondMins: number,
 *   idleReturnMins: number, tokensPerCall: number, looksPerHour: number,
 *   estimatedTokensPerHour: number, cappedTokensPerHour: number }} ProactiveSettings
 * @typedef {{ view: ProactiveSettings, consent: string }} ProactiveState
 * @typedef {{ key: string, message: string }} RuleViolation
 * @typedef {{ summary: string, violations: RuleViolation[] }} RuleSaveError
 * @typedef {{ tokensPerCall: number, looksPerHour: number,
 *   estimatedTokensPerHour: number, cappedTokensPerHour: number,
 *   violations: RuleViolation[] }} RulePreview
 * @typedef {{ persist: boolean, retainDays: number, detailKeep: number, showCost: boolean,
 *   pricePerMInput: number | null, pricePerMOutput: number | null }} UsageRules
 * @typedef {{ calls: number, inputTokens: number, outputTokens: number, cachedTokens: number,
 *   images: number, spoke: number, silent: number, errors: number, overBudget: number }} UsageTotals
 * @typedef {{ dialogue: UsageTotals, proactive: UsageTotals }} UsageSides
 * @typedef {{ at: number, mode: string, trigger: string, outcome: string,
 *   inputTokens: number, outputTokens: number, images: number, bodyChars: number,
 *   latencyMs: number }} UsageCall
 * @typedef {{ today: UsageSides, week: UsageSides, recent: UsageCall[], hourCalls: number,
 *   hourTokens: number, persisted: boolean, persistSetting: boolean, issues: string[] }} UsageView
 * @typedef {{ clearedHours: number, clearedCalls: number, issues: string[] }} UsageClearView
 * @typedef {{ key: string, rulesKey: string, label: string, value: number, default: number,
 *   min: number, max: number, unit: string, applies: string }} AdvancedField
 * @typedef {{ id: string, when: string, response: string, enabled: boolean }} ActivationRow
 * @typedef {{ budgets: AdvancedField[], debounce: AdvancedField[], persona: AdvancedField[],
 *   activation: ActivationRow[], deniedApps: string[], visualApps: string[],
 *   rulesPath: string, rulesChangedOnDisk: boolean }} AdvancedState
 */

const $ = (/** @type {string} */ id) => /** @type {HTMLElement} */ (document.getElementById(id));
/** @param {string} page */
const $nav = (page) => /** @type {HTMLElement} */ (document.querySelector(`.nav-item[data-page="${page}"]`));
const agentSelect = /** @type {HTMLSelectElement} */ ($("agent"));
const hotkeySelect = /** @type {HTMLSelectElement} */ ($("hotkey"));
const recordActivity = /** @type {HTMLInputElement} */ ($("record-activity"));
const rememberText = /** @type {HTMLInputElement} */ ($("remember-text"));
const activitySettle = /** @type {HTMLInputElement} */ ($("a-span-settle"));
const appFilter = /** @type {HTMLInputElement} */ ($("app-filter"));
const languageSelect = /** @type {HTMLSelectElement} */ ($("language"));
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
  if (page === "advanced") loadAdvanced();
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
  nav.setAttribute(
    "aria-label",
    show ? tf(t("settings.nav.attention", "{name}, needs attention"), { name }) : name,
  );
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

/* ---- General -------------------------------------------------------------- */

/** What a saved choice resolves to while this process runs. @param {SettingsState} s @param {string} choice */
function effectiveLanguage(s, choice) {
  return choice === "system" ? s.systemLanguage : choice;
}

/** @param {SettingsState} s */
function renderLanguage(s) {
  languageSelect.value = s.language;
  // Restarting is only offered when the saved choice would actually change the interface.
  $("relaunch-row").hidden = effectiveLanguage(s, s.language) === s.activeLanguage;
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
  modelInput.placeholder = openai
    ? t("settings.model.placeholder.model-openai", "e.g. deepseek-chat")
    : claudeCode
      ? t("settings.model.placeholder.model-claude-default", "Claude Code's default")
      : "claude-opus-5-5";
  $("base-url-hint").textContent = openai
    ? t("settings.model.hint.base-openai", "The API root, usually ending in /v1. Blank uses https://api.openai.com/v1. Use https:// unless the endpoint is on this machine.")
    : claudeCode
      ? t("settings.model.hint.base-claude-code", "Claude Code's ANTHROPIC_BASE_URL. Blank uses https://api.anthropic.com.")
      : t("settings.model.hint.base-anthropic", "Blank uses https://api.anthropic.com. Use https:// unless the endpoint is on this machine.");
  apiKey.placeholder = openai
    ? t("settings.model.placeholder.key-optional", "API key (optional for local endpoints)")
    : claudeCode
      ? t("settings.model.placeholder.key-auth-token", "API key or auth token")
      : t("settings.model.placeholder.key-anthropic", "Anthropic API key");
  $("api-key-hint").textContent = claudeCode
    ? t("settings.model.hint.key-claude-code", "Kept in the OS credential store, passed only to the Claude Code CLI that Tweakie starts.")
    : tf(
        t("settings.model.hint.key-env", "Kept in the OS credential store. {name} is used only when no key is saved here."),
        { name: openai ? "OPENAI_API_KEY" : "ANTHROPIC_API_KEY" },
      );
}

/** @param {SettingsState} s */
function renderSecretStatus(s) {
  if (s.secretNote) {
    showStatus(
      "api-status",
      s.agent === "claude-code-api-key"
        ? tf(t("settings.model.status.secret-unavailable", "Secure storage unavailable ({note}), so no key can be saved."), { note: s.secretNote })
        : tf(
            t(
              "settings.model.status.secret-unavailable-env",
              "Secure storage unavailable ({note}). Set {name} before launching instead.",
            ),
            { note: s.secretNote, name: s.agent === "openai-compatible" ? "OPENAI_API_KEY" : "ANTHROPIC_API_KEY" },
          ),
      "warn",
    );
  } else if (s.apiKeySaved) {
    showStatus(
      "api-status",
      t("settings.model.status.key-saved", "A key is saved in secure storage. The field stays empty for safety."),
      "ok",
    );
  } else if (s.keyFromEnv) {
    const name = s.agent === "openai-compatible" ? "OPENAI_API_KEY" : "ANTHROPIC_API_KEY / ANTHROPIC_AUTH_TOKEN";
    showStatus(
      "api-status",
      tf(
        t("settings.model.status.from-env", "Using {name} from the environment. Save a key here to stop depending on the shell."),
        { name },
      ),
      "muted",
    );
  } else if (s.agent === "openai-compatible") {
    showStatus(
      "api-status",
      t("settings.model.status.no-key-local", "No key saved (fine for a local endpoint)."),
      "muted",
    );
  } else {
    showStatus("api-status", t("settings.model.status.no-key", "No key saved yet."), "warn");
  }
}

/** @param {SettingsState} s */
function providerNote(s) {
  if (s.provider) {
    return tf(t("settings.model.status.ready", "Ready: {provider}"), { provider: s.provider });
  }
  if (s.agent === "claude-code") {
    return t("settings.model.status.claude-unavailable", "Claude Code is not available.");
  }
  if (s.agent === "claude-code-api-key") {
    return s.apiKeySaved
      ? t("settings.model.status.cli-missing", "Claude Code CLI not found. Install it from claude.com/claude-code.")
      : t("settings.model.status.enter-key", "Enter the API key, then click Save key.");
  }
  if (s.agent === "anthropic-api" && !s.apiKeySaved && !s.keyFromEnv) {
    return t(
      "settings.model.status.anthropic-needs-key",
      "Anthropic API needs an API key. Enter it below and click Save key.",
    );
  }
  if (!s.baseUrl) return t("settings.model.status.enter-base", "Enter the base URL and click Save model.");
  if (!s.model) return t("settings.model.status.enter-model", "Enter the model id and click Save model.");
  return t(
    "settings.model.status.not-connected",
    "Not connected yet. Check the base URL and model, then click Save model.",
  );
}

async function refresh() {
  /** @type {SettingsState} */
  const s = await invoke("settings_state");
  renderLanguage(s);
  fill(agentSelect, s.agents, s.agent);
  fill(hotkeySelect, s.hotkeys, s.hotkey);
  recordActivity.checked = s.recordActivity;
  rememberText.checked = s.rememberText;
  recordSupported = s.recordSupported;
  if (proactiveDirty) {
    // A refresh fired by another control must not overwrite un-saved Proactive values (F6).
    /** @type {HTMLInputElement} */ ($("p-enabled")).checked = s.proactive.enabled;
  } else {
    fillProactive(s.proactive);
  }
  renderActivityMemory(s);
  applyConsent(s.proactiveConsent);
  // Same rule for the Usage form: an edit waits for its own Save (F13).
  if (!usageDirty) fillUsageRules(s.usageRules);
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
    // Same rule as the other forms: an edit waits for its own Save (F8).
    if (!modelDirty) fillModelFields(s);
    renderSecretStatus(s);
  }

  const provider = $("provider");
  provider.className = s.provider ? "callout ok" : "callout warn";
  provider.textContent = providerNote(s);
  // The rail flags the pages that still need a decision; settled pages stay bare.
  flagPage("model", !s.provider);

  const note = $("hotkey-note");
  note.hidden = !s.hotkeyNote;
  note.textContent = s.hotkeyNote
    ? tf(
        t("settings.shortcut.note", "{note}. Use the tray menu, or pick a different shortcut."),
        { note: s.hotkeyNote },
      )
    : "";
  flagPage("shortcut", !!s.hotkeyNote);

  renderPermissions(s);
  renderAccessPill(s);
  // A rules file that exists but was ignored leaves the defaults (and no Visual list) in
  // effect; say so rather than letting the fallback be silent.
  const rulesNote = $("rules-note");
  rulesNote.hidden = !s.rulesNote;
  rulesNote.textContent = s.rulesNote ?? "";
  // The same refusal must be visible on Advanced, whose values are then the defaults (F5).
  const advRulesNote = $("adv-rules-note");
  advRulesNote.hidden = !s.rulesNote;
  advRulesNote.textContent = s.rulesNote ?? "";
  rulesRejected = !!s.rulesNote;
  // A hand edit to rules.toml is only applied by Reload, so the page says it is waiting.
  const mtimeNote = $("rules-mtime");
  mtimeNote.hidden = !s.rulesChangedOnDisk;
  mtimeNote.textContent = s.rulesChangedOnDisk
    ? t("settings.rules.changed", "rules.toml changed on disk. Reload to apply the hand edit; saves are refused until you do.")
    : "";
  flagPage("advanced", s.rulesChangedOnDisk || !!s.rulesNote);
  if (currentPage === "usage") loadUsage();
  if (currentPage === "advanced") {
    setAdvancedChanged(s.rulesChangedOnDisk);
    // Redraw from the file unless the page holds edits its own Save has not accepted yet.
    if (!advancedDirty) loadAdvanced();
  }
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
    pill.textContent = t("settings.access.pill.none", "No permissions reported");
  } else if (missing === 0) {
    pill.className = "pill ok";
    pill.textContent = t("settings.access.pill.all", "All granted");
  } else {
    pill.className = "pill warn";
    pill.textContent = tf(t("settings.access.pill.some", "{granted} of {total} granted"), { granted, total });
  }
  flagPage("access", missing > 0 || s.rulesChangedOnDisk || !!s.rulesNote);
}

/** @param {SettingsState} s */
function renderPermissions(s) {
  const list = $("permissions");
  if (s.permissions.length === 0) {
    list.replaceChildren(Object.assign(document.createElement("div"), {
      className: "row status",
      textContent: tf(
        t("settings.access.driver-no-permissions", "The {platform} driver doesn't report permissions yet."),
        { platform: s.platform },
      ),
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
      const grant = Object.assign(document.createElement("button"), {
        textContent: t("settings.access.grant", "Grant…"),
        className: "btn",
      });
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
  if (!app.running) {
    return runningAppsKnown
      ? t("settings.access.app.not-running", "Not running")
      : t("settings.access.app.status-unknown", "Running status unavailable");
  }
  return app.windows == null
    ? ""
    : tn("settings.access.app.window", app.windows, `${app.windows} window`, `${app.windows} windows`);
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
    ? tf(t("settings.access.app.count-filtered", "{shown} of {total}"), { shown: rows.length, total: all.length })
    : tn("settings.access.app.count", all.length, "1 app", `${all.length} apps`);
  if (rows.length === 0) {
    list.replaceChildren(Object.assign(document.createElement("div"), {
      className: "row status",
      textContent: all.length === 0
        ? t("settings.access.app.empty", "No running apps to show. Open an app, then click Refresh.")
        : tf(
            t("settings.access.app.no-match", "No app matches “{query}”."),
            { query: appFilter.value.trim() },
          ),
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
        textContent: t(
          "settings.access.app.stale",
          "This path no longer exists. Turn access off, then enable the app's new path if it reappears.",
        ),
      }));
    }
    const toggle = document.createElement("input");
    toggle.type = "checkbox";
    toggle.className = "switch";
    toggle.setAttribute("role", "switch");
    toggle.setAttribute(
      "aria-label",
      tf(t("settings.access.app.toggle-label", "Allow Tweakie to look at {app}"), { app: app.label }),
    );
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
  note.textContent = t("settings.access.loading", "Loading running apps…");
  try {
    runningApps = await invoke("running_apps");
    runningAppsKnown = true;
    note.textContent = "";
  } catch (e) {
    runningApps = [];
    runningAppsKnown = false;
    note.className = "status warn";
    note.textContent = tf(
      t("settings.access.load-failed", "Could not list running apps: {error}. Saved permissions are unchanged."),
      { error: String(e) },
    );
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
  ["p-dwell-first", "dwellFirstMins"],
  ["p-dwell-second", "dwellSecondMins"],
  ["p-idle-return", "idleReturnMins"],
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

/** @type {Record<string, string>} */
const PROACTIVE_ID_BY_FIELD = Object.fromEntries(PROACTIVE_FIELDS.map(([id, key]) => [key, id]));

/**
 * The three paces the Proactive page shows. Each also sets the hourly and daily ceilings and the
 * early-look timing, so choosing one is a complete, valid answer; Fine-tuning is only for people
 * who want a number the presets do not cover. The values the fields already hold are compared to
 * these, so a saved rules file with an exact preset reads as that preset.
 */
/** @type {Record<string, Record<string, number>>} */
const PROACTIVE_PRESETS = {
  quiet: {
    lookEverySecs: 1800,
    maxCallsPerHour: 2,
    maxBubblesPerDay: 1,
    dwellFirstMins: 30,
    dwellSecondMins: 60,
    idleReturnMins: 30,
  },
  balanced: {
    lookEverySecs: 900,
    maxCallsPerHour: 6,
    maxBubblesPerDay: 5,
    dwellFirstMins: 20,
    dwellSecondMins: 60,
    idleReturnMins: 20,
  },
  frequent: {
    lookEverySecs: 300,
    maxCallsPerHour: 10,
    maxBubblesPerDay: 6,
    dwellFirstMins: 10,
    dwellSecondMins: 20,
    idleReturnMins: 10,
  },
};

/** @param {string} id */
function fieldNumber(id) {
  return Number(/** @type {HTMLInputElement} */ ($(id)).value) || 0;
}

/** Whether the platform has a recorder, so the recent-activity reminder is meaningful. */
let recordSupported = true;

/** Shows the one reminder this page has: Proactive is on, but there is nothing to look at. */
function updateProactiveActivityHint() {
  const enabled = /** @type {HTMLInputElement} */ ($("p-enabled")).checked;
  $("p-activity-hint").hidden = !(enabled && recordSupported && !recordActivity.checked);
}

/** The Pace select mirrors the numbers; a hand edit that no longer matches a preset reads Custom. */
function syncPreset() {
  if (presetEdited) {
    /** @type {HTMLSelectElement} */ ($("p-preset")).value = "custom";
    return;
  }
  /** @type {Record<string, number>} */
  const current = {};
  for (const [id, key] of PROACTIVE_FIELDS) current[key] = fieldNumber(id);
  const match = Object.entries(PROACTIVE_PRESETS).find(([, preset]) =>
    Object.entries(preset).every(([key, value]) => current[key] === value),
  );
  /** @type {HTMLSelectElement} */ ($("p-preset")).value = match ? match[0] : "custom";
}

/** @param {string} name */
function applyPreset(name) {
  const preset = PROACTIVE_PRESETS[name];
  if (!preset) return;
  for (const [key, value] of Object.entries(preset)) {
    const id = PROACTIVE_ID_BY_FIELD[key];
    if (!id) continue;
    /** @type {HTMLInputElement} */ ($(id)).value = String(value);
  }
  presetEdited = false;
  proactiveDirty = true;
  syncPreset();
  schedulePreview();
}

/** The gate's answer to the first-run question: `unasked`, `granted` or `declined`. */
/** @type {string} */
let proactiveConsent = "unasked";
/** The user tried the switch while the question was unanswered: show it now. */
let consentPromptWanted = false;
/**
 * The Proactive fields hold edits not saved yet. A rules-changed refresh then leaves them alone:
 * toggling the switch or saving another page must not revert typed values (F6).
 */
let proactiveDirty = false;
/**
 * A Fine-tuning field was edited, or Custom was chosen, since the last preset. Sticky across
 * refreshes and saves: a refresh must not snap the select back to a preset the user changed.
 * Applying a preset clears it; a relaunch re-derives the pace from the saved values.
 */
let presetEdited = false;
/** The Activity settle field has an edit that its save has not accepted yet (F13). */
let activityDirty = false;
/** The Usage form has an edit that its Save has not accepted yet (F13). */
let usageDirty = false;
/**
 * The Model form holds edits not saved yet. A background refresh (window focus, a rules or
 * recording event) then leaves the endpoint, model id and image switch alone (F8).
 */
let modelDirty = false;

/** @param {string} consent */
function applyConsent(consent) {
  proactiveConsent = consent;
  $("p-declined").hidden = consent !== "declined";
  $("p-consent").hidden = !(consentPromptWanted && consent === "unasked");
  updateProactiveActivityHint();
}

/**
 * Applies the switch and the consent answer only. The numeric fields keep whatever the user has
 * typed until a save succeeds (F6); `fillProactive` is for load and for a saved view.
 * @param {ProactiveState} state
 */
function applyProactiveState(state) {
  /** @type {HTMLInputElement} */ ($("p-enabled")).checked = state.view.enabled;
  if (state.consent !== "unasked") consentPromptWanted = false;
  applyConsent(state.consent);
}

/** @param {ProactiveSettings} p */
function fillProactive(p) {
  /** @type {HTMLInputElement} */ ($("p-enabled")).checked = p.enabled;
  for (const [id, key] of PROACTIVE_FIELDS) {
    /** @type {any} */ (/** @type {HTMLInputElement} */ ($(id))).value = String(p[key]);
  }
  /** @type {HTMLSelectElement} */ ($("p-image-consent")).value = p.imageConsent;
  syncPreset();
  renderProactiveCost(p);
}

/**
 * The Activity page's second entry for the settle value and its read-only retention line. Both
 * numbers come from Rust: the settle value is the `[proactive]` one the Proactive page edits, and
 * the retention window is derived from `look-every-secs`, so the page copies no formula.
 * @param {SettingsState} s
 */
function renderActivityMemory(s) {
  // A refresh from another control must not overwrite a value typed here but not yet saved.
  if (!activityDirty) activitySettle.value = String(s.proactive.textSpanSettleSecs);
  const minutes = Math.round(s.eventRetentionSecs / 60);
  $("activity-retention").textContent = tf(
    t(
      "settings.activity.retention",
      "Screens, window switches and clicks are kept for about {minutes} minutes — 30, or one and a half look intervals when you look less often. Page text stays until it is replaced by newer pages or the memory clears.",
    ),
    { minutes },
  );
}

/**
 * The §4.2 estimate, shown beside the fields. The numbers always come from Rust
 * (`preview_rules`): the formula has one home, so the page cannot drift from what validation
 * enforces. `violations` are the errors a save of the same input would be refused with; a plain
 * view from Rust has none, so the list is passed separately and defaults to empty (F1).
 * @param {RulePreview | ProactiveSettings} preview
 * @param {RuleViolation[]} [violations]
 */
function renderProactiveCost(preview, violations = []) {
  const bubbles = fieldNumber("p-bubbles");
  const looks = preview.looksPerHour;
  const lookText = tn(
    "settings.proactive.cost.looks",
    looks,
    "1 look",
    `${looks} looks`,
  );
  const bubbleText = tn(
    "settings.proactive.cost.bubbles",
    bubbles,
    "1 bubble",
    `${bubbles} bubbles`,
  );
  $("proactive-cost").textContent = tf(
    t(
      "settings.proactive.cost",
      "≈ {tokens} tokens/hour ({looks} × {per}) · capped at {cap}/hour · up to {bubbles}/day",
    ),
    {
      tokens: formatTokens(preview.estimatedTokensPerHour),
      looks: lookText,
      per: formatTokens(preview.tokensPerCall),
      cap: formatTokens(preview.cappedTokensPerHour),
      bubbles: bubbleText,
    },
  );
  renderViolations(violations);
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

/** Proactive fields, with one preview in flight at a time and a 150 ms debounce. */
let previewTimer = /** @type {ReturnType<typeof setTimeout> | null} */ (null);
let previewSeq = 0;
function schedulePreview() {
  if (previewTimer != null) clearTimeout(previewTimer);
  previewTimer = setTimeout(runPreview, 150);
}
async function runPreview() {
  const seq = ++previewSeq;
  const input = proactiveInputFromForm();
  try {
    /** @type {RulePreview} */
    const preview = await invoke("preview_rules", { input });
    if (seq !== previewSeq) return;
    renderProactiveCost(preview, preview.violations);
  } catch {
    // A preview is advisory: the typed value stays visible and Save reports the real error.
  }
}

/* ---- Rule errors --------------------------------------------------------- */

/**
 * Rule keys of the `[proactive]` table → the inputs that show them. The page's ids abbreviate
 * (`p-span-keep` for `text-span-keep`), so the mapping is explicit rather than derived from the
 * key. `text-span-settle-secs` has two entries — the Proactive page and the Activity page — and a
 * refusal highlights both.
 * @type {Record<string, string[]>}
 */
const PROACTIVE_FIELD_IDS = {
  "look-every-secs": ["p-look-every"],
  "body-chars": ["p-body-chars"],
  "dialogue-body-chars": ["p-dialogue-body"],
  "text-floor": ["p-text-floor"],
  "dwell-first-mins": ["p-dwell-first"],
  "dwell-second-mins": ["p-dwell-second"],
  "idle-return-mins": ["p-idle-return"],
  "text-span-chars": ["p-span-chars"],
  "text-span-keep": ["p-span-keep"],
  "text-span-settle-secs": ["p-span-settle", "a-span-settle"],
  "digest-span-chars": ["p-digest-chars"],
  "digest-spans-per-call": ["p-digest-spans"],
  "history-looks": ["p-history"],
  "max-calls-per-hour": ["p-calls"],
  "max-bubbles-per-day": ["p-bubbles"],
  "dedup-topic-mins": ["p-dedup"],
  "max-tokens-per-hour": ["p-max-tokens"],
};

/**
 * The dotted rule key a violation names → the inputs that show it.
 * @param {string} key
 * @returns {string[]}
 */
function fieldsForViolation(key) {
  const [table, name] = key.split(".");
  if (table === "proactive") return PROACTIVE_FIELD_IDS[name] ?? [];
  if (table === "usage") {
    const id = USAGE_FIELD_IDS[name];
    return id ? [id] : [];
  }
  // Advanced rows are rendered from Rust's own field list, so the key→input mapping is built
  // while they render instead of being copied here.
  if (table === "budgets" || table === "debounce" || table === "persona") {
    const id = ADVANCED_RULE_IDS.get(key);
    return id ? [id] : [];
  }
  return [];
}

/** @type {Record<string, string>} */
const USAGE_FIELD_IDS = {
  persist: "u-persist",
  "retain-days": "u-retain",
  "detail-keep": "u-detail",
  "show-cost": "u-show-cost",
  "price-per-m-input": "u-price-in",
  "price-per-m-output": "u-price-out",
};

/** @param {RuleViolation[]} violations */
function renderViolations(violations) {
  clearViolations();
  // A refused proactive value must not hide inside the closed Fine-tuning fold.
  if (violations.some((v) => v.key.startsWith("proactive."))) {
    /** @type {HTMLDetailsElement} */ ($("p-fine-tune")).open = true;
  }
  for (const v of violations) {
    for (const id of fieldsForViolation(v.key)) {
      const input = document.getElementById(id);
      if (!input) continue;
      input.classList.add("invalid");
      input.setAttribute("aria-invalid", "true");
      const hint = document.createElement("div");
      hint.className = "field-error";
      hint.textContent = v.message;
      (input.closest(".field") ?? input.parentElement)?.append(hint);
    }
  }
}

function clearViolations() {
  for (const input of document.querySelectorAll(".invalid")) {
    input.classList.remove("invalid");
    input.removeAttribute("aria-invalid");
  }
  for (const hint of document.querySelectorAll(".field-error")) hint.remove();
}

/** The one-line text for a refused save (the fields carry the details). @param {unknown} e */
function errorText(e) {
  if (e && typeof e === "object" && "summary" in e && typeof e.summary === "string") {
    return e.summary;
  }
  return String(e);
}

/* ---- Usage ---------------------------------------------------------------- */

/** `[catalog key, English]`, so an unknown trigger still shows its raw name. */
const USAGE_TRIGGERS = {
  hotkey: ["usage.trigger.ask", "ask"],
  dwell: ["usage.trigger.dwell", "dwell"],
  baseline: ["usage.trigger.scheduled", "scheduled"],
  "switch-burst": ["usage.trigger.switch-burst", "switch burst"],
  "content-changed": ["usage.trigger.content-changed", "content changed"],
  "idle-return": ["usage.trigger.idle-return", "back from idle"],
};
const USAGE_OUTCOMES = {
  spoke: ["usage.outcome.spoke", "spoke"],
  silent: ["usage.outcome.silent", "silent"],
  error: ["usage.outcome.error", "error"],
  "over-budget": ["usage.outcome.over-budget", "over budget"],
};
const ACTIVATION_TRIGGERS = {
  "mouse-move": ["activation.when.mouse-move", "Mouse move"],
  "window-move": ["activation.when.window-move", "Window move"],
  "typing-start": ["activation.when.typing-start", "Typing start"],
  "selection-stable": ["activation.when.selection-stable", "Selection stable"],
  "video-pause-or-seek": ["activation.when.video-pause-or-seek", "Video pause or seek"],
  "error-dialog": ["activation.when.error-dialog", "Error dialog"],
  hotkey: ["activation.when.hotkey", "Hotkey"],
  explicit: ["activation.when.explicit", "Explicit"],
};
const ACTIVATION_RESPONSES = {
  "mechanical-only": ["activation.response.mechanical-only", "Mechanical only"],
  "session-or-animation": ["activation.response.session-or-animation", "Session or animation"],
  "strong-trigger": ["activation.response.strong-trigger", "Strong trigger"],
};

/** @param {Record<string, [string, string]>} map @param {string} value */
function mappedLabel(map, value) {
  const pair = map[value];
  return pair ? t(pair[0], pair[1]) : titleCase(value);
}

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
function usageSide(totals, kind) {
  // An over-budget attempt counts as no call but must still be visible: it is the gate saying
  // why nothing was spent (F8).
  if (totals.calls === 0 && totals.overBudget === 0) {
    return t("settings.usage.no-calls", "No calls.");
  }
  const parts = [];
  if (totals.calls > 0) {
    parts.push(
      tn("settings.usage.calls", totals.calls, `${totals.calls} call`, `${totals.calls} calls`),
    );
    parts.push(
      tf(
        t("settings.usage.tokens", "{tokens} tokens"),
        { tokens: formatTokens(totals.inputTokens + totals.outputTokens) },
      ),
    );
  }
  if (kind === "proactive") {
    parts.push(
      tn("settings.usage.bubbles", totals.spoke, `${totals.spoke} bubble`, `${totals.spoke} bubbles`),
    );
  }
  if (totals.silent) {
    parts.push(tf(t("settings.usage.silent", "{count} silent"), { count: totals.silent }));
  }
  if (totals.images) {
    parts.push(
      tn("settings.usage.images", totals.images, `${totals.images} image`, `${totals.images} images`),
    );
  }
  if (totals.errors) {
    parts.push(tf(t("settings.usage.failed", "{count} failed"), { count: totals.errors }));
  }
  if (totals.overBudget) {
    parts.push(tf(t("settings.usage.over-budget", "{count} over budget"), { count: totals.overBudget }));
  }
  const cost = usageCost(totals);
  if (cost != null) {
    parts.push(tf(t("settings.usage.cost", "≈ ${cost}"), { cost: cost.toFixed(2) }));
  }
  return parts.join(" · ");
}

/** @param {UsageTotals} totals */
function usageCost(totals) {
  if (!usageRules.showCost) return null;
  const input = usageRules.pricePerMInput;
  const output = usageRules.pricePerMOutput;
  if (input == null && output == null) return null;
  const cost = (totals.inputTokens / 1e6) * (input ?? 0) + (totals.outputTokens / 1e6) * (output ?? 0);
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
    usageRow(t("settings.usage.side.ask", "Ask"), usageSide(sides.dialogue, "dialogue")),
    usageRow(t("settings.usage.side.proactive", "Proactive"), usageSide(sides.proactive, "proactive")),
  );
}

/** @param {UsageCall} call */
function usageRecentRow(call) {
  const when = new Date(call.at * 1000).toLocaleTimeString(I18N_LOCALE, {
    hour: "2-digit",
    minute: "2-digit",
  });
  const title = [
    when,
    call.mode === "proactive"
      ? t("settings.usage.side.proactive", "Proactive")
      : t("settings.usage.side.ask", "Ask"),
    mappedLabel(USAGE_TRIGGERS, call.trigger),
    tf(t("settings.usage.arrow", "→ {outcome}"), { outcome: mappedLabel(USAGE_OUTCOMES, call.outcome) }),
  ].join(" · ");
  const detail = [
    tf(t("settings.usage.in-out", "{input} in / {output} out"), {
      input: formatTokens(call.inputTokens),
      output: formatTokens(call.outputTokens),
    }),
  ];
  if (call.images) {
    detail.push(
      tn("settings.usage.images", call.images, `${call.images} image`, `${call.images} images`),
    );
  }
  detail.push(
    tf(t("settings.usage.latency", "{seconds} s"), { seconds: (call.latencyMs / 1000).toFixed(1) }),
  );
  return usageRow(title, detail.join(" · "));
}

/** @param {UsageView} view */
function renderUsage(view) {
  renderUsageList("usage-today", view.today);
  renderUsageList("usage-week", view.week);
  const hour = $("usage-hour");
  hour.className = "pill";
  hour.textContent = view.hourCalls === 0
    ? t("settings.usage.hour.none", "This hour: no calls")
    : tf(t("settings.usage.hour.tokens", "This hour: {tokens} tokens"), {
        tokens: formatTokens(view.hourTokens),
      });

  const recent = $("usage-recent");
  if (view.recent.length === 0) {
    recent.replaceChildren(Object.assign(document.createElement("div"), {
      className: "row status",
      textContent: t("settings.usage.none-run", "No calls this run."),
    }));
  } else {
    recent.replaceChildren(...view.recent.slice(0, 50).map(usageRecentRow));
  }

  const storage = $("usage-storage");
  const notes = [];
  // `persisted` describes the ledger this run opened; the saved setting only takes effect at
  // the next launch. Say which one is running instead of comparing them as if they were the
  // same thing (F10).
  const warn = view.issues.length > 0;
  if (view.persisted === view.persistSetting) {
    if (!view.persisted) {
      // Off is the user's choice, not a broken store (F7).
      notes.push(
        t(
          "settings.usage.persistence.off",
          "Persistence is off for hourly totals, so the hourly budget restarts with Tweakie.",
        ),
      );
    }
  } else if (view.persisted) {
    notes.push(
      t(
        "settings.usage.persistence.pending-off",
        "This run still saves hourly totals; the saved setting stops saving them from the next launch.",
      ),
    );
  } else {
    notes.push(
      warn
        ? t(
            "settings.usage.persistence.unsaved",
            "Hourly totals could not be saved, so the hourly budget restarts with Tweakie.",
          )
        : t(
            "settings.usage.persistence.pending-on",
            "This run keeps hourly totals in memory; the saved setting starts saving them from the next launch.",
          ),
    );
  }
  notes.push(...view.issues);
  storage.className = warn ? "status warn" : "status";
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
    status.textContent = tf(t("settings.usage.load-failed", "Could not read usage: {error}"), {
      error: String(e),
    });
  }
}

/* ---- Advanced ------------------------------------------------------------- */

/**
 * The Advanced page edits the numeric rule tables that have no home on the other pages. Rows,
 * values, defaults and ranges all come from `advanced_state`, so the page cannot drift from the
 * tables that enforce them; this file only lays them out and remembers which row changed.
 */
let advancedDirty = false;
/** rules.toml exists but was rejected: the defaults are in effect, so the page must say so. */
let rulesRejected = false;
/** @type {AdvancedState | null} */
let advancedView = null;
/** rules key (`budgets.oneshot-model-max-tokens`) → the input that shows it. */
/** @type {Map<string, string>} */
const ADVANCED_RULE_IDS = new Map();

/** @param {string} word */
function titleCase(word) {
  return word.replace(/-/g, " ").replace(/^./, (c) => c.toUpperCase());
}

/**
 * One numeric row. The dot and Reset appear only while the value differs from Rust's default,
 * so a settled page stays quiet.
 * @param {AdvancedField} field
 */
function advancedRow(field) {
  const row = document.createElement("div");
  row.className = "row";
  const text = document.createElement("span");
  text.className = "row-text";
  const title = document.createElement("span");
  title.className = "row-title";
  title.textContent = field.label;
  const dot = Object.assign(document.createElement("span"), { className: "row-dot" });
  dot.hidden = true;
  title.append(dot);
  text.append(
    title,
    Object.assign(document.createElement("span"), {
      className: "row-desc",
      textContent: tf(
        t(
          "settings.advanced.field-note",
          "Default {default} {unit} · range {min}–{max} · takes effect: {applies}",
        ),
        {
          default: field.default,
          unit: field.unit,
          min: field.min,
          max: field.max,
          applies: field.applies,
        },
      ),
    }),
  );
  const control = document.createElement("span");
  control.className = "adv-input";
  const input = document.createElement("input");
  input.type = "number";
  input.id = `adv-${field.key}`;
  input.min = String(field.min);
  input.max = String(field.max);
  input.value = String(field.value);
  input.setAttribute("aria-label", field.label);
  ADVANCED_RULE_IDS.set(field.rulesKey, input.id);
  const unit = Object.assign(document.createElement("span"), { className: "hint", textContent: field.unit });
  const reset = Object.assign(document.createElement("button"), {
    className: "btn ghost row-reset",
    textContent: t("settings.advanced.row-reset", "Reset"),
    type: "button",
  });
  reset.hidden = true;
  const sync = () => {
    const changed = Number(input.value) !== field.default;
    dot.hidden = !changed;
    reset.hidden = !changed;
  };
  input.addEventListener("input", () => {
    advancedDirty = true;
    sync();
  });
  reset.onclick = () => {
    input.value = String(field.default);
    input.dispatchEvent(new Event("input", { bubbles: true }));
    input.focus();
  };
  sync();
  control.append(input, unit, reset);
  row.append(text, control);
  return row;
}

/** @param {string} id @param {AdvancedField[]} fields */
function renderAdvancedFields(id, fields) {
  $(id).replaceChildren(...fields.map(advancedRow));
}

/**
 * Triggers are data: the file decides which rows exist and what they respond with. Only the
 * enable switch is editable here, so an unknown mapping cannot be invented from the page.
 * @param {ActivationRow[]} rows
 */
function renderActivation(rows) {
  const list = $("adv-activation");
  if (rows.length === 0) {
    list.replaceChildren(Object.assign(document.createElement("div"), {
      className: "row status",
      textContent: t("settings.advanced.no-activation", "No activation rows in the file."),
    }));
    return;
  }
  list.replaceChildren(...rows.map((row) => {
    const label = document.createElement("label");
    label.className = "row";
    const text = document.createElement("span");
    text.className = "row-text";
    text.append(
      Object.assign(document.createElement("span"), {
        className: "row-title",
        textContent: mappedLabel(ACTIVATION_TRIGGERS, row.when),
      }),
      Object.assign(document.createElement("span"), {
        className: "row-desc",
        textContent: `${mappedLabel(ACTIVATION_RESPONSES, row.response)} · ${row.id}`,
      }),
    );
    const toggle = document.createElement("input");
    toggle.type = "checkbox";
    toggle.className = "switch";
    toggle.setAttribute("role", "switch");
    toggle.setAttribute(
      "aria-label",
      tf(t("settings.advanced.enable", "Enable {when}"), {
        when: mappedLabel(ACTIVATION_TRIGGERS, row.when),
      }),
    );
    toggle.checked = row.enabled;
    toggle.dataset.activationId = row.id;
    toggle.addEventListener("change", () => {
      advancedDirty = true;
    });
    label.append(text, toggle);
    return label;
  }));
}

/** @param {boolean} changed */
function setAdvancedChanged(changed) {
  $("adv-changed").hidden = !changed;
  // A rejected file keeps the rail flag too: the values shown are defaults, not the file's.
  flagPage("advanced", changed || rulesRejected);
}

/** @param {AdvancedState} state */
function renderAdvanced(state) {
  advancedView = state;
  ADVANCED_RULE_IDS.clear();
  renderAdvancedFields("adv-budgets", state.budgets);
  renderAdvancedFields("adv-debounce", state.debounce);
  renderAdvancedFields("adv-persona", state.persona);
  renderActivation(state.activation);
  /** @type {HTMLTextAreaElement} */ ($("adv-denied-apps")).value = state.deniedApps.join("\n");
  /** @type {HTMLTextAreaElement} */ ($("adv-visual-apps")).value = state.visualApps.join("\n");
  const path = $("adv-path");
  path.textContent = state.rulesPath;
  path.title = state.rulesPath;
  setAdvancedChanged(state.rulesChangedOnDisk);
}

/**
 * Reads the tables into the page. Unsaved edits win over a plain load (F3): a navigation to the
 * page, or a response that arrives after typing began, must not wipe the draft. A Reload passes
 * `force` because the command has just adopted the file, so the form must adopt it too (F1).
 * @param {boolean} [force]
 */
async function loadAdvanced(force = false) {
  if (advancedDirty && !force) return;
  try {
    /** @type {AdvancedState} */
    const state = await invoke("advanced_state");
    // Edits started while the read was in flight: keep them.
    if (advancedDirty && !force) return;
    advancedDirty = false;
    renderAdvanced(state);
  } catch (e) {
    showStatus(
      "adv-rules-status",
      tf(t("settings.advanced.read-failed", "Could not read advanced settings: {error}"), {
        error: String(e),
      }),
      "error",
    );
  }
}

/** @param {string} raw */
function wholeNumber(raw) {
  // The inputs accept `1.5` and `-1`; the command's u64 cannot. Range validation then names the
  // field instead of a deserialization error (F4).
  const value = Math.trunc(Number(raw));
  return Number.isFinite(value) && value > 0 ? value : 0;
}

/** The Advanced inputs that the command would refuse, checked before invoking it (F4). */
function advancedProblems() {
  /** @type {RuleViolation[]} */
  const problems = [];
  const fields = [
    ...(advancedView?.budgets ?? []),
    ...(advancedView?.debounce ?? []),
    ...(advancedView?.persona ?? []),
  ];
  for (const field of fields) {
    const input = /** @type {HTMLInputElement | null} */ (document.getElementById(`adv-${field.key}`));
    const value = Number(input?.value);
    if (!Number.isInteger(value) || value < field.min || value > field.max) {
      problems.push({
        key: field.rulesKey,
        message: tf(
          t(
            "settings.advanced.range",
            "must be a whole number in {min}..={max} (got {value})",
          ),
          {
            min: field.min,
            max: field.max,
            value: input?.value || t("settings.advanced.nothing", "nothing"),
          },
        ),
      });
    }
  }
  return problems;
}

function advancedInputFromForm() {
  const values = (/** @type {AdvancedField[]} */ fields) => {
    /** @type {Record<string, number>} */
    const out = {};
    for (const field of fields) {
      const input = /** @type {HTMLInputElement | null} */ (document.getElementById(`adv-${field.key}`));
      out[field.key] = input ? wholeNumber(input.value) : field.value;
    }
    return out;
  };
  /** @type {string[]} */
  const activation = [];
  for (const toggle of document.querySelectorAll("#adv-activation input[data-activation-id]")) {
    const input = /** @type {HTMLInputElement} */ (toggle);
    if (input.checked) activation.push(/** @type {string} */ (input.dataset.activationId));
  }
  /** @param {string} id */
  const lines = (id) => /** @type {HTMLTextAreaElement} */ ($(id)).value.split(/\r?\n/);
  const persona = advancedView ? advancedView.persona[0] : undefined;
  const personaInput = persona
    ? /** @type {HTMLInputElement | null} */ (document.getElementById(`adv-${persona.key}`))
    : null;
  return {
    budgets: values(advancedView?.budgets ?? []),
    debounce: values(advancedView?.debounce ?? []),
    personaComments: personaInput ? wholeNumber(personaInput.value) : 0,
    activation,
    deniedApps: lines("adv-denied-apps"),
    visualApps: lines("adv-visual-apps"),
  };
}

/** @param {AdvancedField[]} fields */
function resetAdvancedGroup(fields) {
  for (const field of fields) {
    const input = /** @type {HTMLInputElement | null} */ (document.getElementById(`adv-${field.key}`));
    if (!input) continue;
    input.value = String(field.default);
    input.dispatchEvent(new Event("input", { bubbles: true }));
  }
}

async function checkClaudeCode() {
  $("cc-status").textContent = t("settings.model.checking", "Checking…");
  $("cc-status").textContent = await invoke("claude_code_status");
}

/* ---- Wiring --------------------------------------------------------------- */

languageSelect.onchange = async () => {
  try {
    await invoke("set_language", { language: languageSelect.value });
    await refresh();
    const needsRelaunch = !$("relaunch-row").hidden;
    showStatus(
      "general-status",
      needsRelaunch
        ? t("settings.general.saved-needs-relaunch", "Language saved. Relaunch Tweakie to apply it.")
        : t("settings.general.saved", "Language saved."),
      "ok",
    );
  } catch (e) {
    showStatus("general-status", String(e), "error");
    refresh();
  }
};

$("relaunch-btn").onclick = () => {
  $("relaunch-btn").disabled = true;
  showStatus(
    "general-status",
    t("settings.general.relaunching", "Restarting Tweakie…"),
    "muted",
  );
  // The process exits before the command can resolve; the catch is only for a failed spawn.
  invoke("relaunch").catch(() => {
    $("relaunch-btn").disabled = false;
  });
};

agentSelect.onchange = async () => {
  apiKey.value = "";
  try {
    await invoke("set_agent", { agent: agentSelect.value });
  } catch (e) {
    showStatus("model-status", String(e), "error");
    return;
  }
  // A new agent redraws its own endpoint hints, so the Model form follows the saved values.
  modelDirty = false;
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

rememberText.onchange = async () => {
  await invoke("set_remember_text", { enabled: rememberText.checked }).catch(alert);
  refresh();
};

// The Activity page's settle entry edits the same `[proactive]` value as the Proactive page:
// refused input shows the same field-level error, on both entries.
activitySettle.addEventListener("input", () => {
  activityDirty = true;
});
activitySettle.onchange = async () => {
  const note = $("activity-settle-note");
  note.className = "status";
  note.textContent = "";
  clearViolations();
  try {
    /** @type {ProactiveState} */
    const state = await invoke("set_text_span_settle", { seconds: fieldNumber("a-span-settle") });
    activityDirty = false;
    activitySettle.value = String(state.view.textSpanSettleSecs);
    applyProactiveState(state);
  } catch (e) {
    note.className = "status warn";
    note.textContent = errorText(e);
    if (e && typeof e === "object" && "violations" in e) {
      renderViolations(/** @type {RuleSaveError} */ (e).violations);
    }
  }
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
    // The save accepted these values; the refresh below may replace the form again.
    modelDirty = false;
    await refresh();
    showStatus("model-status", t("settings.model.saved", "Model settings saved."), "ok");
  } catch (e) {
    showStatus("model-status", String(e), "error");
  }
};

$("connection-test").onclick = async () => {
  testButton.disabled = true;
  showStatus("connection-status", t("settings.model.testing", "Testing…"), "muted");
  try {
    const enteredKey = apiKey.value.trim();
    const result = await invoke("test_connection", {
      baseUrl: baseUrl.value.trim(),
      model: modelInput.value.trim(),
      supportsImages: supportsImages.checked,
      apiKey: enteredKey || null,
    });
    const keep = enteredKey && !keySaved
      ? t("settings.model.test-keep-key", " Click “Save key” to keep this key.")
      : "";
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
    showStatus("api-status", t("settings.model.key-first", "Enter a key first."), "error");
    return;
  }
  try {
    await invoke("save_api_key", { key });
    apiKey.value = "";
    await refresh();
    showStatus("api-status", t("settings.model.key-saved", "Key saved in secure storage."), "ok");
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

for (const input of [baseUrl, modelInput, supportsImages]) {
  input.addEventListener("input", () => {
    modelDirty = true;
  });
  input.addEventListener("change", () => {
    modelDirty = true;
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
  $("proactive-status").className = "status";
  $("proactive-status").textContent = t("settings.saving", "Saving…");
  clearViolations();
  try {
    /** @type {ProactiveState} */
    const state = await invoke("save_proactive_rules", { input: proactiveInputFromForm() });
    proactiveDirty = false;
    fillProactive(state.view);
    applyProactiveState(state);
    showStatus(
      "proactive-status",
      t("settings.proactive.saved", "Proactive settings saved and in effect."),
      "ok",
    );
  } catch (e) {
    renderViolations(/** @type {RuleSaveError} */ (e)?.violations ?? []);
    showStatus("proactive-status", errorText(e), "error");
  }
};

$("p-enabled").onchange = async () => {
  const toggle = /** @type {HTMLInputElement} */ ($("p-enabled"));
  // Turning it on is the one action the prompt gates; turning it off never needs a question.
  if (toggle.checked && proactiveConsent !== "granted") {
    toggle.checked = false;
    consentPromptWanted = true;
    applyConsent(proactiveConsent);
    showStatus(
      "proactive-status",
      proactiveConsent === "declined"
        ? t("settings.proactive.declined-hint", "You said no to proactive looks. Use “Ask me again” to reopen the question.")
        : t("settings.proactive.answer-hint", "Answer the question above to turn proactive looks on."),
      "warn",
    );
    return;
  }
  try {
    /** @type {ProactiveState} */
    const state = await invoke("set_proactive_enabled", { enabled: toggle.checked });
    applyProactiveState(state);
    showStatus(
      "proactive-status",
      toggle.checked
        ? t("settings.proactive.on", "Proactive looks are on.")
        : t("settings.proactive.off", "Proactive looks are off."),
      "ok",
    );
  } catch (e) {
    toggle.checked = !toggle.checked;
    showStatus("proactive-status", errorText(e), "error");
  }
};

$("p-consent-yes").onclick = async () => {
  try {
    /** @type {ProactiveState} */
    const state = await invoke("grant_proactive_consent");
    applyProactiveState(state);
    showStatus("proactive-status", t("settings.proactive.on", "Proactive looks are on."), "ok");
  } catch (e) {
    showStatus("proactive-status", errorText(e), "error");
  }
};

$("p-consent-no").onclick = async () => {
  try {
    /** @type {ProactiveState} */
    const state = await invoke("decline_proactive_consent");
    applyProactiveState(state);
    showStatus(
      "proactive-status",
      t("settings.proactive.stay-off", "Proactive looks stay off. Nothing is sent."),
      "muted",
    );
  } catch (e) {
    showStatus("proactive-status", errorText(e), "error");
  }
};

$("p-ask-again").onclick = async () => {
  try {
    /** @type {ProactiveState} */
    const state = await invoke("ask_proactive_consent_again");
    applyProactiveState(state);
    consentPromptWanted = true;
    applyConsent(state.consent);
    showStatus(
      "proactive-status",
      t("settings.proactive.answer-hint", "Answer the question above to turn proactive looks on."),
      "muted",
    );
  } catch (e) {
    showStatus("proactive-status", errorText(e), "error");
  }
};

for (const [id] of PROACTIVE_FIELDS) {
  $(id).addEventListener("input", () => {
    presetEdited = true;
    proactiveDirty = true;
    syncPreset();
    schedulePreview();
  });
}
$("p-image-consent").addEventListener("change", () => {
  proactiveDirty = true;
  schedulePreview();
});
$("p-preset").onchange = () => {
  const name = /** @type {HTMLSelectElement} */ ($("p-preset")).value;
  if (name === "custom") {
    // Keep the manual choice across refreshes even while the six pace numbers still match.
    presetEdited = true;
    syncPreset();
    return;
  }
  applyPreset(name);
};
$("p-activity-enable").onclick = async () => {
  try {
    await invoke("set_record_activity", { enabled: true });
    await refresh();
    showStatus(
      "proactive-status",
      t("settings.proactive.activity-on", "Recent activity is on. Proactive looks can now draw on it."),
      "ok",
    );
  } catch (e) {
    showStatus("proactive-status", errorText(e), "error");
  }
};

for (const id of ["u-persist", "u-show-cost", "u-price-in", "u-price-out", "u-retain", "u-detail"]) {
  $(id).addEventListener("input", () => {
    usageDirty = true;
  });
  $(id).addEventListener("change", () => {
    usageDirty = true;
  });
}

$("usage-rules-save").onclick = async () => {
  const status = $("usage-rules-status");
  status.className = "status";
  status.textContent = t("settings.saving", "Saving…");
  try {
    /** @type {UsageRules} */
    const saved = await invoke("save_usage_rules", { input: usageRuleInputFromForm() });
    usageDirty = false;
    fillUsageRules(saved);
    await loadUsage();
    status.className = "status ok";
    status.textContent = t(
      "settings.usage.saved",
      "Usage settings saved. Keeping totals on disk takes effect from the next launch.",
    );
  } catch (e) {
    renderViolations(/** @type {RuleSaveError} */ (e)?.violations ?? []);
    status.className = "status error";
    status.textContent = errorText(e);
  }
};

$("usage-refresh").onclick = () => loadUsage();

// The clear confirmation is a native dialog so focus stays inside it and Esc cancels. Its text
// names what is and is not reset before the button does anything.
const usageDialog = /** @type {HTMLDialogElement} */ ($("usage-clear-dialog"));
$("usage-clear").onclick = () => usageDialog.showModal();
$("usage-clear-cancel").onclick = () => usageDialog.close();
usageDialog.addEventListener("click", (e) => {
  // A click on the backdrop lands on the dialog element itself, but so does a click on the
  // dialog's own padding; only the backdrop is outside its box (F11).
  const box = usageDialog.getBoundingClientRect();
  const outside =
    e.clientX < box.left ||
    e.clientX > box.right ||
    e.clientY < box.top ||
    e.clientY > box.bottom;
  if (e.target === usageDialog && outside) usageDialog.close();
});
$("usage-clear-confirm").onclick = async () => {
  usageDialog.close();
  const status = $("usage-status");
  try {
    /** @type {UsageClearView} */
    const result = await invoke("clear_usage");
    await loadUsage();
    const hours =
      result.clearedHours === 0
        ? t("settings.usage.cleared.none", "No hourly totals were stored")
        : tn(
            "settings.usage.cleared.hours",
            result.clearedHours,
            "Cleared 1 hourly bucket",
            `Cleared ${result.clearedHours} hourly buckets`,
          );
    const calls =
      result.clearedCalls === 0
        ? ""
        : tn(
            "settings.usage.cleared.calls",
            result.clearedCalls,
            "; 1 recent call",
            `; ${result.clearedCalls} recent calls`,
          );
    const issues = result.issues.length
      ? tf(t("settings.usage.cleared.issues", " The store reported: {issues}"), {
          issues: result.issues.join(" "),
        })
      : "";
    status.className = result.issues.length ? "status warn" : "status ok";
    status.textContent = tf(
      t(
        "settings.usage.cleared.tail",
        "{hours}{calls}. This hour's budget starts from 0 again.{issues}",
      ),
      { hours, calls, issues },
    );
  } catch (e) {
    status.className = "status error";
    status.textContent = String(e);
  }
};
$("rules-reload").onclick = async () => {
  showStatus("rules-reload-status", t("settings.reloading", "Reloading…"), "muted");
  try {
    await invoke("reload_rules");
    // Adopt the file here too: a draft on Advanced must not overwrite what was just reloaded.
    await loadAdvanced(true);
    await refresh();
    const rejected = !$("rules-note").hidden;
    showStatus(
      "rules-reload-status",
      rejected
        ? t("settings.rules.rejected", "Reloaded, but the file was rejected; the defaults are in effect.")
        : t("settings.rules.reloaded", "Rule file reloaded."),
      rejected ? "warn" : "ok",
    );
  } catch (e) {
    showStatus("rules-reload-status", errorText(e), "error");
  }
};

$("adv-reload").onclick = async () => {
  showStatus("adv-rules-status", t("settings.reloading", "Reloading…"), "muted");
  try {
    await invoke("reload_rules");
    // The app now holds the file's values; the form must adopt them even if it held a draft,
    // or its next Save would overwrite what was just loaded (F1).
    await loadAdvanced(true);
    await refresh();
    const rejected = !$("rules-note").hidden;
    showStatus(
      "adv-rules-status",
      rejected
        ? t("settings.rules.rejected", "Reloaded, but the file was rejected; the defaults are in effect.")
        : t("settings.rules.reloaded", "Rule file reloaded."),
      rejected ? "warn" : "ok",
    );
  } catch (e) {
    showStatus("adv-rules-status", errorText(e), "error");
  }
};

$("adv-open").onclick = async () => {
  try {
    await invoke("open_rules_file");
    showStatus(
      "adv-rules-status",
      t("settings.advanced.opened", "Opened rules.toml in the default editor."),
      "muted",
    );
  } catch (e) {
    showStatus(
      "adv-rules-status",
      tf(t("settings.advanced.open-failed", "Could not open rules.toml: {error}"), { error: String(e) }),
      "error",
    );
  }
};

$("advanced-save").onclick = async () => {
  // The page has not read the tables yet: there is nothing coherent to save.
  if (!advancedView) return;
  clearViolations();
  const problems = advancedProblems();
  if (problems.length > 0) {
    renderViolations(problems);
    showStatus("advanced-status", t("settings.advanced.fix-fields", "Fix the highlighted fields."), "error");
    return;
  }
  showStatus("advanced-status", t("settings.saving", "Saving…"), "muted");
  try {
    /** @type {AdvancedState} */
    const state = await invoke("save_advanced", { input: advancedInputFromForm() });
    advancedDirty = false;
    renderAdvanced(state);
    showStatus(
      "advanced-status",
      t("settings.advanced.saved", "Advanced settings saved and in effect."),
      "ok",
    );
  } catch (e) {
    renderViolations(/** @type {RuleSaveError} */ (e)?.violations ?? []);
    showStatus("advanced-status", errorText(e), "error");
  }
};

/** @param {string} id @param {() => void} run */
function onGroupReset(id, run) {
  $(id).onclick = (e) => {
    // The button sits inside a <summary>; without this the click would also fold the group.
    e.preventDefault();
    e.stopPropagation();
    advancedDirty = true;
    run();
  };
}
onGroupReset("adv-budgets-reset", () => {
  if (advancedView) resetAdvancedGroup(advancedView.budgets);
});
onGroupReset("adv-debounce-reset", () => {
  if (advancedView) resetAdvancedGroup(advancedView.debounce);
});
onGroupReset("adv-persona-reset", () => {
  if (advancedView) resetAdvancedGroup(advancedView.persona);
});
onGroupReset("adv-privacy-reset", () => {
  // Both lists default to empty; clearing widens capture, so it waits for Save like any edit.
  for (const id of ["adv-denied-apps", "adv-visual-apps"]) {
    /** @type {HTMLTextAreaElement} */ ($(id)).value = "";
  }
});

for (const id of ["adv-denied-apps", "adv-visual-apps"]) {
  $(id).addEventListener("input", () => {
    advancedDirty = true;
  });
}

// The tray toggles recording too; keep the switch in step with it.
listen("recording-changed", () => refresh());
// Coming back to the window re-reads the state, which compares rules.toml's mtime: a hand edit
// made while the window was behind another one shows its Reload hint on arrival.
window.addEventListener("focus", () => refresh());
// A rules save or a hand-edit reload changes what every reader sees; redraw from the state.
listen("rules-changed", () => refresh());

// A window opened for one flow (the macOS recording notice) arrives as settings.html#activity;
// an unknown id falls back to Model inside showPage.
showPage(location.hash.replace(/^#/, "") || "model");
refresh().then(() => {
  if (agentSelect.value === "claude-code") checkClaudeCode();
  loadRunningApps();
});
