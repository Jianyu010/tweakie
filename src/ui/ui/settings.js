// @ts-check
// "Connect your agent", model endpoint, permission checklist and shortcut. Port of SettingsView.swift.
// The window has four pages (Model, Access, Activity, Shortcut) sharing one document: the rail only
// toggles which page is shown, so every control keeps working while it is off screen.

/** @type {any} */
const TAURI = /** @type {any} */ (window).__TAURI__;
const { invoke } = TAURI.core;
const { listen } = TAURI.event;
// The component runtime is a classic script loaded before this file; it is the only global.
// @ts-ignore -- declared in settings-ui.js
const UI = SettingsUI;

/**
 * @typedef {{ id: string, title: string }} Choice
 * @typedef {{ id: string, label: string, granted: boolean | null }} PermissionRow
 * @typedef {{ id: string, label: string }} AllowedApp
 * @typedef {{ apps: AllowedApp[], staleApps: string[] }} AllowedAppsState
 * @typedef {{ id: string, label: string, windows: number | null }} RunningApp
 * @typedef {{ id: string, label: string, windows: number | null, running: boolean }} AppAccessRow
 * @typedef {{ perSession: number, perHour: number }} GrantBudget
 * @typedef {{ app: string, verbs: string[], mode: string, budget: GrantBudget | null }} GrantView
 * @typedef {{ grants: GrantView[], changed: boolean, warning: string | null }} GrantsRevokeView
 * @typedef {{ language: string, activeLanguage: string, systemLanguage: string,
 *   agent: string, agents: Choice[], provider: string | null,
 *   baseUrl: string | null, model: string | null, supportsImages: boolean,
 *   apiKeySaved: boolean, keyFromEnv: boolean, secretNote: string | null, hotkey: string, hotkeys: Choice[],
 *   hotkeyNote: string | null, defaultMode: string, agentLoopAvailable: boolean,
 *   agentLoopReason: string | null, recordActivity: boolean, rememberText: boolean,
 *   eventRetentionSecs: number, recordSupported: boolean,
 *   allowedApps: AllowedApp[], staleApps: string[], permissions: PermissionRow[],
 *   platform: string, rulesNote: string | null, appAccessNote: string | null,
 *   proactive: ProactiveSettings,
 *   proactiveConsent: string, looksActive: boolean, looksReason: string | null,
 *   usageRules: UsageRules, rulesChangedOnDisk: boolean, grants: GrantView[],
 *   grantsNote: string | null,
 *   exportDir: { dir: string | null, isDefault: boolean, exists: boolean } }} SettingsState
 * @typedef {{ enabled: boolean, lookEverySecs: number, bodyTokens: number,
 *   dialogueBodyTokens: number, textSpanTokens: number, textSpanKeep: number,
 *   textSpanSend: number, textSpanSettleSecs: number, digestSpanTokens: number,
 *   digestSpansPerCall: number,
 *   historyLooks: number, maxCallsPerHour: number, maxBubblesPerDay: number,
 *   dedupTopicMins: number, maxTokensPerHour: number, textFloorTokens: number,
 *   imageConsent: string, lookRefreshMs: number, tokensPerCall: number, looksPerHour: number,
 *   estimatedTokensPerHour: number, cappedTokensPerHour: number }} ProactiveSettings
 * @typedef {{ view: ProactiveSettings, consent: string, looksActive: boolean,
 *   looksReason: string | null }} ProactiveState
 * @typedef {{ key: string, message: string }} RuleViolation
 * @typedef {{ summary: string, violations: RuleViolation[] }} RuleSaveError
 * @typedef {{ tokensPerCall: number, looksPerHour: number,
 *   estimatedTokensPerHour: number, cappedTokensPerHour: number,
 *   violations: RuleViolation[] }} RulePreview
 * @typedef {{ persist: boolean, retainDays: number, detailKeep: number, showCost: boolean,
 *   pricePerMInput: number | null, pricePerMOutput: number | null }} UsageRules
 * @typedef {{ calls: number, inputTokens: number, outputTokens: number, cachedTokens: number,
 *   images: number, spoke: number, tool: number, silent: number, errors: number,
 *   overBudget: number }} UsageTotals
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
 *   activation: ActivationRow[], rulesPath: string,
 *   rulesChangedOnDisk: boolean }} AdvancedState
 */

const $ = (/** @type {string} */ id) => /** @type {HTMLElement} */ (document.getElementById(id));
/** @param {string} page */
const $nav = (page) => /** @type {HTMLElement} */ (document.querySelector(`.nav-item[data-page="${page}"]`));
const agentSelect = /** @type {HTMLSelectElement} */ ($("agent"));
const hotkeySelect = /** @type {HTMLSelectElement} */ ($("hotkey"));
const recordActivity = /** @type {HTMLInputElement} */ ($("record-activity"));
const rememberText = /** @type {HTMLInputElement} */ ($("remember-text"));
const appFilter = /** @type {HTMLInputElement} */ ($("app-filter"));
const languageSelect = /** @type {HTMLSelectElement} */ ($("language"));
const defaultModeSelect = /** @type {HTMLSelectElement} */ ($("default-mode"));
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
/** The key the in-flight save sent, so the field is emptied only if it still holds that key. */
let sentApiKey = "";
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

/** Form and immediate controllers are created in the wiring section, before the first refresh. */
/** @type {any} */
let modelForm = null;
/** @type {any} */
let apiForm = null;
/** @type {any} */
let proactiveForm = null;
/** @type {any} */
let usageForm = null;
/** One form per Advanced card: a save writes only that card's group. @type {any[]} */
let advancedForms = [];
/** @type {any} */
let languageControl = null;
/** @type {any} */
let agentControl = null;
/** @type {any} */
let defaultModeControl = null;
/** @type {any} */
let recordControl = null;
/** @type {any} */
let proactiveRecordControl = null;
/** @type {any} */
let rememberControl = null;
/** @type {any} */
let hotkeyControl = null;
/** @type {any} */
let pageTextForm = null;
/** @type {any} */
let recentActivityForm = null;
/** @type {any} */
let questionSendsForm = null;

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
  // A full refresh also re-reads the rules banner and rail flag, then redraws Advanced; a bare
  // `loadAdvanced` would leave the only Reload button hidden after a hand edit lands on disk.
  if (page === "advanced") refresh();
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
  UI.status($(id), text, kind);
}

/**
 * A refused rule save can be the first sign that rules.toml changed under the window. The form
 * runtime raises the same event; bespoke handlers use this so the page re-reads state and reveals
 * the one banner and its Reload.
 * @param {unknown} error
 */
function announceSaveError(error) {
  window.dispatchEvent(new CustomEvent("settings-save-error", { detail: error }));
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
  if (languageControl) languageControl.refresh(s.language);
  else languageSelect.value = s.language;
  // Restarting is only offered when the saved choice would actually change the interface.
  $("relaunch-row").hidden = effectiveLanguage(s, s.language) === s.activeLanguage;
}

/* ---- Model ---------------------------------------------------------------- */

/**
 * The hosts `inference`'s Rust client treats as loopback (`is_loopback`): `localhost`, any
 * `.localhost` name, `::1`, or a real 127/8 IPv4 address. Matching by IP text, not prefix, so a
 * remote name such as `127.relay.example` still gets the warning.
 * @param {string} host
 */
function isLoopbackHost(host) {
  const name = host.replace(/^\[|\]$/g, "").toLowerCase();
  if (name === "localhost" || name.endsWith(".localhost")) return true;
  if (name === "::1") return true;
  const v4 = /^(\d{1,3})\.(\d{1,3})\.(\d{1,3})\.(\d{1,3})$/.exec(name);
  if (!v4) return false;
  const octets = v4.slice(1).map(Number);
  return octets.every((octet) => octet <= 255) && octets[0] === 127;
}

/**
 * A remote plain-HTTP endpoint is used as given, the same way the ask path uses it, but the key
 * and screen text then travel unencrypted. Loopback never leaves the machine, so it says nothing.
 */
function renderPlaintextWarning() {
  let remoteHttp = false;
  try {
    const url = new URL(baseUrl.value.trim());
    remoteHttp = url.protocol === "http:" && !isLoopbackHost(url.hostname);
  } catch {
    // Empty or not a URL yet: nothing to judge.
  }
  $("plaintext-warning").hidden = !remoteHttp;
}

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
  renderPlaintextWarning();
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
  agentControl?.adopt();
  fill(hotkeySelect, s.hotkeys, s.hotkey);
  hotkeyControl?.adopt();
  if (recordControl) recordControl.refresh(s.recordActivity);
  else recordActivity.checked = s.recordActivity;
  if (rememberControl) rememberControl.refresh(s.rememberText);
  else rememberText.checked = s.rememberText;
  /** @type {HTMLInputElement} */ ($("p-enabled")).checked = s.proactive.enabled;
  proactiveForm?.refresh(s.proactive);
  // The three cards that own a part of `[proactive]` each refresh from the same view, so a
  // background change reaches every card while its own draft stays untouched.
  pageTextForm?.refresh(s.proactive);
  recentActivityForm?.refresh(s.proactive);
  questionSendsForm?.refresh(s.proactive);
  renderActivityRetention(s);
  renderExportDir(s.exportDir);
  applyConsent(s.proactiveConsent);
  renderProactiveStatus(s.proactive.enabled, s.looksActive, s.looksReason);
  looksActive = s.looksActive;
  looksReason = s.looksReason ?? "";
  recordSupported = s.recordSupported;
  renderRecordReminder();
  // The Activity switch warns that it also takes proactive looks with it, but only while they
  // are actually on (#420).
  $("record-proactive-note").hidden = !(s.recordActivity && s.proactive.enabled);
  proactiveRecordControl?.refresh(s.recordActivity);
  // A draft waits for its own Save; a clean form follows the state.
  usageForm?.refresh(s.usageRules);
  if (!savingAllowedApps) {
    allowedApps = s.allowedApps;
    staleApps = s.staleApps;
    renderAllowedApps();
  }
  if (revokeInFlight) {
    // A state read that began before the revoke's policy write must not repaint the older list.
    grantsRefreshSkipped = true;
  } else {
    renderGrants(s.grants ?? [], Boolean(s.grantsNote));
    const grantsNote = s.grantsNote ?? "";
    $("grants-note").hidden = grantsNote === "";
    $("grants-note").textContent = grantsNote;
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
  // The default mode is a capability too: the loop needs an agent that runs Tweakie's tools.
  const stepOption = /** @type {HTMLOptionElement | null} */ (
    defaultModeSelect.querySelector('option[value="agent-loop"]')
  );
  if (stepOption) stepOption.disabled = !s.agentLoopAvailable;
  defaultModeControl?.refresh(s.defaultMode ?? "single-turn");
  const modeNote = $("default-mode-note");
  modeNote.hidden = s.agentLoopAvailable;
  modeNote.textContent = s.agentLoopAvailable ? "" : (s.agentLoopReason ?? "");
  keySaved = s.apiKeySaved;
  if (isApiAgent(s.agent)) {
    modelForm?.refresh(s);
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
  renderAppAccessNote(s);
  renderRulesBanner(s);
  flagPage("advanced", s.rulesChangedOnDisk || !!s.rulesNote);
  if (currentPage === "usage") loadUsage();
  if (currentPage === "advanced") {
    // Redraw from the file unless the page holds edits its own Save has not accepted yet.
    loadAdvanced();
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

/**
 * The one-time #417 migration turned some switches off because the old never-captured list
 * overruled them. The note says which, beside the switches themselves; it is not the rules
 * banner, which only reports a rejected `rules.toml`.
 * @param {SettingsState} s
 */
function renderAppAccessNote(s) {
  const note = $("app-access-note");
  note.hidden = !s.appAccessNote;
  note.textContent = s.appAccessNote ?? "";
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
      grant.onclick = async () => {
        try {
          await invoke("request_permission", { id: p.id });
          showStatus("perm-status", "", "muted");
          await refresh();
        } catch (e) {
          showStatus("perm-status", errorText(e), "error");
        }
      };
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
  UI.status($("allowed-app-note"), t("settings.access.loading", "Loading running apps…"), "muted");
  try {
    runningApps = await invoke("running_apps");
    runningAppsKnown = true;
    UI.status($("allowed-app-note"), "", "muted");
  } catch (e) {
    runningApps = [];
    runningAppsKnown = false;
    UI.status(
      $("allowed-app-note"),
      tf(
        t("settings.access.load-failed", "Could not list running apps: {error}. Saved permissions are unchanged."),
        { error: String(e) },
      ),
      "warn",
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
  UI.status($("allowed-app-note"), "", "muted");
  renderAllowedApps();
  try {
    /** @type {AllowedAppsState} */
    const saved = await invoke("set_allowed_apps", { apps: allowedApps });
    allowedApps = saved.apps;
    staleApps = saved.staleApps;
  } catch (e) {
    allowedApps = previous;
    UI.status($("allowed-app-note"), String(e), "warn");
  } finally {
    savingAllowedApps = false;
    renderAllowedApps();
  }
}

/* ---- Standing action grants ----------------------------------------------- */

/** @param {GrantView} grant */
function grantDetail(grant) {
  const parts = [
    tf(t("settings.access.grants.verbs", "Verbs: {verbs}"), { verbs: grant.verbs.join(", ") }),
    grant.mode === "background"
      ? t("settings.access.grants.mode-background", "Background")
      : t("settings.access.grants.mode-inline", "Inline"),
  ];
  if (grant.budget) {
    parts.push(
      tf(t("settings.access.grants.budget", "{session} per conversation · {hour} per hour"), {
        session: grant.budget.perSession,
        hour: grant.budget.perHour,
      }),
    );
  }
  return parts.join(" · ");
}

/** @param {GrantView[]} grants @param {boolean} unavailable */
function renderGrants(grants, unavailable) {
  const list = $("grants");
  if (grants.length === 0) {
    list.replaceChildren(
      Object.assign(document.createElement("div"), {
        className: "row status",
        textContent: unavailable
          ? t(
              "settings.access.grants.unavailable",
              "Grants are unavailable until the policy file can be read.",
            )
          : t(
              "settings.access.grants.empty",
              'No standing action grants. One appears here after you allow an app "always".',
            ),
      }),
    );
    return;
  }
  list.replaceChildren(
    ...grants.map((grant) => {
      const row = document.createElement("div");
      row.className = "row";
      const text = document.createElement("span");
      text.className = "row-text";
      text.append(
        Object.assign(document.createElement("span"), {
          className: "row-title",
          textContent: grant.app,
        }),
      );
      text.append(
        Object.assign(document.createElement("span"), {
          className: "row-desc",
          textContent: grantDetail(grant),
        }),
      );
      const button = document.createElement("button");
      button.className = "btn ghost";
      button.textContent = t("settings.access.grants.revoke", "Revoke");
      button.setAttribute(
        "aria-label",
        tf(t("settings.access.grants.revoke-label", "Revoke the actions allowed for {app}"), {
          app: grant.app,
        }),
      );
      button.onclick = () => revokeGrant(grant);
      row.append(text, button);
      return row;
    }),
  );
}

/** @param {boolean} busy */
function setGrantsBusy(busy) {
  $("grants")
    .querySelectorAll("button")
    .forEach((button) => {
      button.disabled = busy;
    });
  $("grants-refresh").disabled = busy;
}

/** One revoke at a time: two overlapping responses can arrive out of order, and the older one
 * would repaint a list that still contains a grant the other request removed. */
let revokeInFlight = false;
/** A refresh that landed mid-revoke; it is re-run once the store write has settled. */
let grantsRefreshSkipped = false;

/** @param {GrantView} grant */
async function revokeGrant(grant) {
  if (revokeInFlight) return;
  revokeInFlight = true;
  setGrantsBusy(true);
  const note = $("grant-note");
  UI.status(note, "", "muted");
  try {
    /** @type {GrantsRevokeView} */
    const next = await invoke("revoke_action_grant", {
      app: grant.app,
      verbs: grant.verbs,
      mode: grant.mode,
    });
    // The store write already happened; an audit failure is a warning, not a failed revoke.
    renderGrants(next.grants ?? [], false);
    if (!next.changed) {
      // A repeat, or a row whose verbs the store no longer holds: do not claim a revocation.
      UI.status(
        note,
        next.warning
          ? tf(
              t(
                "settings.access.grants.unchanged-unaudited",
                "{app} had no stored grant for {verbs}; the list is up to date, but the audit line could not be written: {error}.",
              ),
              { verbs: grant.verbs.join(", ") || "—", app: grant.app, error: next.warning },
            )
          : tf(
              t(
                "settings.access.grants.unchanged",
                "{app} had no stored grant for {verbs}; the list is up to date.",
              ),
              { verbs: grant.verbs.join(", ") || "—", app: grant.app },
            ),
        next.warning ? "warn" : "muted",
      );
    } else {
      UI.status(
        note,
        next.warning
          ? tf(
              t(
                "settings.access.grants.revoked-unaudited",
                "Revoked {verbs} for {app}, but the audit line could not be written: {error}. The next such action will ask again.",
              ),
              { verbs: grant.verbs.join(", "), app: grant.app, error: next.warning },
            )
          : tf(
              t(
                "settings.access.grants.revoked",
                "Revoked {verbs} for {app}. The next such action will ask again.",
              ),
              { verbs: grant.verbs.join(", "), app: grant.app },
            ),
        next.warning ? "warn" : "muted",
      );
    }
  } catch (e) {
    UI.status(
      note,
      tf(t("settings.access.grants.failed", "Could not revoke the grant: {error}"), {
        error: String(e),
      }),
      "warn",
    );
  } finally {
    revokeInFlight = false;
    // A successful render rebuilt the rows; after a failure the old ones must re-enable.
    setGrantsBusy(false);
    // A refresh skipped during the flight now reads the store the revoke left behind.
    if (grantsRefreshSkipped) {
      grantsRefreshSkipped = false;
      void refresh();
    }
  }
}

/* ---- Proactive ------------------------------------------------------------ */

/** The full path of the last export, held for "Open containing folder". */
/** @type {string} */
let lastExportPath = "";

/**
 * The export folder the Rust side wrote, its default, and whether it is reachable now.
 * @param {{ dir: string | null, isDefault: boolean, exists: boolean }} view
 */
function renderExportDir(view) {
  const input = /** @type {HTMLInputElement} */ ($("eval-dir"));
  input.value = view.dir ?? "";
  input.title = input.value;
  $("eval-default").disabled = view.isDefault;
  const note = $("eval-dir-note");
  if (!view.dir) {
    note.textContent = t(
      "settings.diagnostics.eval.dir-unavailable",
      "The default folder could not be found. Choose an export location.",
    );
    note.hidden = false;
  } else if (!view.isDefault && !view.exists) {
    note.textContent = t(
      "settings.diagnostics.eval.dir-missing",
      "This folder is missing; an export would fail. Choose another folder or restore the default.",
    );
    note.hidden = false;
  } else {
    note.textContent = "";
    note.hidden = true;
  }
}

/** @param {string} command */
async function exportEval(command) {
  const note = $("eval-status");
  UI.status(note, "", "muted");
  try {
    const saved = await invoke(command);
    lastExportPath = saved.path;
    $("eval-path").textContent = saved.path;
    $("eval-last").hidden = false;
    UI.status(
      note,
      tf(t("settings.diagnostics.eval.exported", "Exported to {path}."), { path: saved.path }),
      "muted",
    );
  } catch (e) {
    $("eval-last").hidden = true;
    UI.status(
      note,
      tf(t("settings.diagnostics.eval.failed", "Could not export the metadata: {error}"), {
        error: String(e),
      }),
      "warn",
    );
  }
}

$("eval-looks").onclick = () => exportEval("export_look_timeline");
$("eval-calls").onclick = () => exportEval("export_tool_calls");

$("eval-choose").onclick = async () => {
  const note = $("eval-status");
  UI.status(note, "", "muted");
  try {
    renderExportDir(await invoke("choose_export_dir"));
  } catch (e) {
    UI.status(
      note,
      tf(t("settings.diagnostics.eval.choose-failed", "Could not change the export location: {error}"), {
        error: String(e),
      }),
      "warn",
    );
  }
};

$("eval-default").onclick = async () => {
  const note = $("eval-status");
  UI.status(note, "", "muted");
  try {
    renderExportDir(await invoke("set_export_dir", { dir: null }));
  } catch (e) {
    UI.status(
      note,
      tf(t("settings.diagnostics.eval.choose-failed", "Could not change the export location: {error}"), {
        error: String(e),
      }),
      "warn",
    );
  }
};

$("eval-open").onclick = async () => {
  if (!lastExportPath) return;
  try {
    await invoke("open_export_folder");
  } catch (e) {
    UI.status(
      $("eval-status"),
      tf(t("settings.diagnostics.eval.open-failed", "Could not open the folder: {error}"), {
        error: String(e),
      }),
      "warn",
    );
  }
};

/** @param {string} id */
function fieldNumber(id) {
  return Number(/** @type {HTMLInputElement} */ ($(id)).value) || 0;
}

/** The gate's answer to the first-run question: `unasked`, `granted` or `declined`. */
/** @type {string} */
let proactiveConsent = "unasked";
/** The user tried the switch while the question was unanswered: show it now. */
let consentPromptWanted = false;

/** @param {string} consent */
function applyConsent(consent) {
  proactiveConsent = consent;
  $("p-declined").hidden = consent !== "declined";
  $("p-consent").hidden = !(consentPromptWanted && consent === "unasked");
}

/** The reason Rust reported for a look that cannot run, or a neutral fallback. */
function looksReasonText(reason) {
  return reason || t("settings.proactive.no-reason", "no reason was reported");
}

/**
 * The one honest "not running" line: the switch can be on while the connected agent cannot
 * answer a look. Rust owns the flag and the reason, so the callout names the actual cause and
 * disappears when a look can run instead of becoming stale copy.
 * @param {boolean} enabled
 * @param {boolean} active
 * @param {string | null} reason
 */
function renderProactiveStatus(enabled, active, reason) {
  const notRunning = enabled && !active;
  $("p-not-running").hidden = !notRunning;
  if (notRunning) {
    $("p-not-running").textContent = tf(
      t("settings.proactive.not-running", "On, but not running: {reason}"),
      { reason: looksReasonText(reason) },
    );
  }
}

/** Platforms that report no recorder never see the reminder. */
let recordSupported = true;
/** Last known "a look can run" flag; save confirmations read it outside Proactive. */
let looksActive = false;
/** Last known reason a look cannot run, for save confirmations outside Proactive. */
let looksReason = "";

/**
 * Recording is the precondition for every look (#420): with none, a look has nothing to read.
 * The switch is therefore disabled while recording is off (or this platform cannot record) and
 * the card right below it says why and offers the way to fix it.
 */
function renderRecordReminder() {
  const recordOn = recordSupported && recordActivity.checked;
  /** @type {HTMLInputElement} */ ($("p-enabled")).disabled = !recordOn;
  $("p-record-reminder").hidden = recordOn;
  // A platform that cannot record has no switch to offer; say why the switch above is dead
  // instead of hiding the only card that mentions recording (#420 F4).
  $("p-record-row").hidden = !recordSupported;
  $("p-record-unsupported").hidden = recordSupported;
  // The consent prompt's affirmative action also needs recording; the backend refuses it
  // otherwise, so do not offer it as usable (#420 F3).
  /** @type {HTMLButtonElement} */ ($("p-consent-yes")).disabled = !recordOn;
  $("p-consent-needs-record").hidden = recordOn;
}

/**
 * "On" means saved, not running: the connected agent has no one-shot endpoint to ask. The
 * switch and the consent answer report from `looksActive` and `looksReason`, like the callout
 * above them.
 * @param {boolean} active
 * @param {string | null} [reason]
 */
function proactiveOnText(active, reason) {
  return active
    ? t("settings.proactive.on", "Proactive looks are on.")
    : tf(
        t("settings.proactive.on-saved", "Proactive looks are on, but not running: {reason}"),
        { reason: looksReasonText(reason ?? looksReason) },
      );
}

/**
 * The banner above every page is the only place a hand-edited or rejected `rules.toml` is
 * reported; Reload lives with it.
 * @param {SettingsState} s
 */
function renderRulesBanner(s) {
  const banner = $("rules-banner");
  banner.hidden = !s.rulesNote && !s.rulesChangedOnDisk;
  // A failed reload wrote its error here; a hidden banner must not keep it for the next one.
  if (banner.hidden) showStatus("rules-reload-status", "", "muted");
  $("rules-banner-text").textContent = s.rulesNote
    ? tf(
        t(
          "settings.rules.rejected-banner",
          "rules.toml was rejected, so the defaults are in effect. {note}",
        ),
        { note: s.rulesNote },
      )
    : s.rulesChangedOnDisk
      ? t(
          "settings.rules.changed",
          "rules.toml changed on disk. Reload to apply the hand edit; saves are refused until you do.",
        )
      : "";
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
  looksActive = state.looksActive;
  looksReason = state.looksReason ?? "";
  renderProactiveStatus(state.view.enabled, state.looksActive, state.looksReason);
  renderRecordReminder();
}

/**
 * Writes a saved `[proactive]` view into the `data-field` controls inside `root`. Every card that
 * shows one of those values fills from the same view, so no page keeps a field-name table.
 * @param {ParentNode} root
 * @param {Record<string, any>} values
 */
function fillFields(root, values) {
  for (const element of root.querySelectorAll("[data-field]")) {
    const input = /** @type {HTMLInputElement | HTMLSelectElement} */ (element);
    const key = input.dataset.field;
    if (key && key in values) input.value = String(values[key]);
  }
}

/**
 * Bounded numbers carry their default and range under the field instead of in the label. The
 * values come from the input's own `data-default`, `min` and `max`, so the line cannot drift from
 * what the control enforces.
 */
function renderFieldMeta() {
  for (const element of document.querySelectorAll(".field-input > input[data-default]")) {
    const input = /** @type {HTMLInputElement} */ (element);
    const field = input.closest(".field");
    if (!field || field.querySelector(".field-meta")) continue;
    const min = input.getAttribute("min");
    const max = input.getAttribute("max");
    const meta = document.createElement("div");
    meta.className = "field-meta";
    meta.textContent =
      min != null && max != null
        ? tf(
            t(
              "settings.field-meta.range",
              "Default {default} · {min}–{max} · saves with this card",
            ),
            { default: input.dataset.default ?? "", min, max },
          )
        : tf(t("settings.field-meta.default", "Default {default} · saves with this card"), {
            default: input.dataset.default ?? "",
          });
    field.append(meta);
  }
}

/**
 * Writes the tuning fields from a saved view.
 * @param {ProactiveSettings} p
 */
function fillProactive(p) {
  /** @type {HTMLInputElement} */ ($("p-enabled")).checked = p.enabled;
  fillFields($("page-proactive"), p);
  syncPace();
  renderProactiveCost(p);
}

/** The interval presets members may pick instead of typing seconds. */
const PACE_PRESETS = ["600", "900", "1800"];
/** Choosing Custom keeps it selected even if the number later equals a preset. */
let paceCustom = false;
/** The last non-preset number, so choosing Custom again restores it. */
/** @type {string | null} */
let lastCustomPace = null;

/**
 * Keeps the pace select in step with the number. A value that is not a preset reads as Custom,
 * but only an explicit Custom choice makes that sticky (`paceCustom`).
 */
function syncPace() {
  const lookEvery = /** @type {HTMLInputElement} */ ($("p-look-every"));
  const value = Number(lookEvery.value);
  const valid = Number.isInteger(value) && value >= 60 && value <= 3600;
  const preset = valid && PACE_PRESETS.includes(String(value));
  // Only a usable interval is worth restoring. A cleared or out-of-range field must not become
  // the value Custom brings back, or Custom would restore a draft that cannot be saved.
  if (valid && !preset) lastCustomPace = String(value);
  if (paceCustom) return;
  /** @type {HTMLSelectElement} */ ($("p-pace")).value = preset ? String(value) : "custom";
}

/** A preset writes the number; Custom keeps the last custom value and leaves focus there. */
function choosePace() {
  const pace = /** @type {HTMLSelectElement} */ ($("p-pace"));
  const lookEvery = /** @type {HTMLInputElement} */ ($("p-look-every"));
  if (pace.value === "custom") {
    if (lastCustomPace != null) lookEvery.value = lastCustomPace;
    paceCustom = true;
    lookEvery.focus();
  } else {
    lookEvery.value = pace.value;
    paceCustom = false;
  }
  lookEvery.dispatchEvent(new Event("input", { bubbles: true }));
}

/**
 * The Activity page's read-only retention line. The window is derived from `look-every-secs` in
 * Rust, so the page copies no formula.
 * @param {SettingsState} s
 */
function renderActivityRetention(s) {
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
 * (`preview_proactive_patch`): the formula has one home, so the page cannot drift from what
 * validation enforces. `violations` are the errors a save of the same input would be refused
 * with; a plain view from Rust has none, so the list is passed separately and defaults to empty
 * (F1).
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
  // A preview is advisory: mark the fields, never move focus or unfold a card while typing.
  UI.violations({ violations }, proactiveForm?.root ?? $("page-proactive"), true);
}

/**
 * The saved part of a card, grouped by each field's own `data-group`. Nothing here keeps a
 * second list of field names: a control added or moved in `settings.html` joins the patch and
 * the dirty check by itself, and a field moved to another card drops out with it. The gates and
 * switches are immediate and never part of a draft or a patch.
 * @param {ParentNode} root
 * @returns {Record<string, Record<string, string | number>>}
 */
function patchFromControls(root) {
  /** @type {Record<string, Record<string, string | number>>} */
  const patch = {};
  for (const element of root.querySelectorAll("[data-field][data-group]")) {
    const field = /** @type {HTMLInputElement | HTMLSelectElement} */ (element);
    const group = /** @type {string} */ (field.dataset.group);
    const key = /** @type {string} */ (field.dataset.field);
    const values = (patch[group] ??= {});
    values[key] =
      field instanceof HTMLSelectElement ? field.value : Number(field.value) || 0;
  }
  return patch;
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
  // The preview merges this patch over the saved rules, exactly as a save would: the groups the
  // page does not show are estimated from their saved values.
  const patch = patchFromControls($("page-proactive"));
  try {
    /** @type {RulePreview} */
    const preview = await invoke("preview_proactive_patch", { patch });
    if (seq !== previewSeq) return;
    renderProactiveCost(preview, preview.violations);
  } catch {
    // A preview is advisory: the typed value stays visible and Save reports the real error.
  }
}

/* ---- Rule errors --------------------------------------------------------- */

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
  baseline: ["usage.trigger.scheduled", "scheduled"],
};
const USAGE_OUTCOMES = {
  spoke: ["usage.outcome.spoke", "spoke"],
  tool: ["usage.outcome.tool", "tool"],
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
  if (totals.tool) {
    parts.push(
      tf(t("settings.usage.tool", "{count} tool rounds"), { count: totals.tool }),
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
  const recentCount = $("usage-recent-count");
  if (view.recent.length === 0) {
    recent.replaceChildren(Object.assign(document.createElement("div"), {
      className: "row status",
      textContent: t("settings.usage.none-run", "No calls this run."),
    }));
    recentCount.textContent = "";
  } else {
    const shown = view.recent.slice(0, 50);
    recent.replaceChildren(...shown.map(usageRecentRow));
    // The list stops at 50 rows; say how many kept calls are behind it instead of hiding them.
    recentCount.textContent = view.recent.length > shown.length
      ? tf(t("settings.usage.recent-count", "Showing {shown} of {kept} kept calls."), {
          shown: shown.length,
          kept: view.recent.length,
        })
      : "";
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
    UI.status(status, "", "muted");
  } catch (e) {
    UI.status(
      status,
      tf(t("settings.usage.load-failed", "Could not read usage: {error}"), { error: String(e) }),
      "warn",
    );
  }
}

/* ---- Advanced ------------------------------------------------------------- */

/**
 * The Advanced page edits the numeric rule tables that have no home on the other pages. Rows,
 * values, defaults and ranges all come from `advanced_state`, so the page cannot drift from the
 * tables that enforce them; this file only lays them out and remembers which row changed.
 */
/** @type {AdvancedState | null} */
let advancedView = null;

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
  input.dataset.field = `adv-${field.key}`;
  input.dataset.ruleKey = field.rulesKey;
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
  input.addEventListener("input", sync);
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
    toggle.dataset.field = `activation-${row.id}`;
    label.append(text, toggle);
    return label;
  }));
}

/**
 * Reads the tables into the page. Unsaved edits win over a plain load (F3): a navigation to the
 * page, or a response that arrives after typing began, must not wipe the draft. A Reload passes
 * `force` because the command has just adopted the file, so every card must adopt it too (F1).
 * @param {boolean} [force]
 */
async function loadAdvanced(force = false) {
  if (advancedForms.length === 0) return;
  try {
    /** @type {AdvancedState} */
    const state = await invoke("advanced_state");
    advancedView = state;
    const path = $("adv-path");
    path.textContent = state.rulesPath;
    path.title = state.rulesPath;
    // Each card renders only its own group and skips its own draft, so a dirty card neither
    // blocks the others from refreshing nor loses the edits it has not saved yet.
    for (const form of advancedForms) form.refresh(state, force);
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

/** The inputs one card would send, checked before invoking the command (F4). */
function advancedProblems(fields) {
  /** @type {RuleViolation[]} */
  const problems = [];
  for (const field of fields ?? []) {
    const input = /** @type {HTMLInputElement | null} */ (document.getElementById(`adv-${field.key}`));
    // A row that left the card is not part of this save; the command omits it too.
    if (!input) continue;
    const value = Number(input.value);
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

/**
 * One group's draft, built from the inputs that are actually on the page. A row that left the
 * card is omitted rather than sent from the server view, so a later move cannot make this card
 * save a value it no longer shows.
 * @param {AdvancedField[] | undefined} fields
 * @returns {Record<string, number>}
 */
function advancedValues(fields) {
  /** @type {Record<string, number>} */
  const out = {};
  for (const field of fields ?? []) {
    const input = document.getElementById(`adv-${field.key}`);
    if (!input) continue;
    out[field.key] = wholeNumber(/** @type {HTMLInputElement} */ (input).value);
  }
  return out;
}

/** The enabled trigger ids, or an empty draft when the card has no rows. */
function activationDraft() {
  const toggles = document.querySelectorAll("#adv-activation input[data-activation-id]");
  if (toggles.length === 0) return {};
  /** @type {string[]} */
  const activation = [];
  for (const toggle of toggles) {
    const input = /** @type {HTMLInputElement} */ (toggle);
    if (input.checked) activation.push(/** @type {string} */ (input.dataset.activationId));
  }
  return { activation };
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

baseUrl.addEventListener("input", renderPlaintextWarning);

modelForm = UI.form({
  name: "model",
  root: $("model-endpoint-card"),
  rules: false,
  read: () => ({
    baseUrl: baseUrl.value.trim(),
    model: modelInput.value.trim(),
    supportsImages: supportsImages.checked,
  }),
  save: (value) => invoke("save_model", value),
  apply: (s) => fillModelFields(s),
  saved: () => t("settings.model.saved", "Model settings saved."),
  afterSave: async () => {
    await refresh();
  },
});

apiForm = UI.form({
  name: "api-key",
  root: $("api-key-card"),
  rules: false,
  read: () => ({ key: apiKey.value.trim() }),
  // An empty field means "no new key", not a draft to save: there is nothing to remove here.
  isEmpty: (/** @type {{ key: string }} */ value) => value.key === "",
  save: async ({ key }) => {
    if (!key) throw new Error(t("settings.model.key-first", "Enter a key first."));
    await invoke("save_api_key", { key });
    sentApiKey = key;
  },
  apply: () => {},
  saved: () => t("settings.model.key-saved", "Key saved in secure storage."),
  afterSave: async () => {
    // The stored key is never echoed back, so empty the field after the save settles — but only
    // while it still holds the key that was sent, so a newer draft typed in the meantime stays.
    if (sentApiKey && apiKey.value.trim() === sentApiKey) {
      apiKey.value = "";
      apiForm?.discard();
    }
    sentApiKey = "";
    await refresh();
  },
});

questionSendsForm = UI.form({
  name: "question-sends",
  root: $("question-sends-card"),
  read: () => patchFromControls($("question-sends-card")),
  save: (patch) => invoke("save_proactive_patch", { patch }),
  apply: (/** @type {ProactiveState | ProactiveSettings} */ value) => {
    fillFields($("question-sends-card"), "view" in value ? value.view : value);
  },
  saved: () =>
    t("settings.model.question-sends.saved", "Saved. New questions use these values."),
});

proactiveForm = UI.form({
  name: "proactive",
  root: $("page-proactive"),
  read: () => patchFromControls($("page-proactive")),
  save: (patch) => invoke("save_proactive_patch", { patch }),
  apply: (/** @type {ProactiveState | ProactiveSettings} */ value) => {
    // A load passes the tuning table; a save passes the state that also carries the switch and
    // consent answer. Both end with the fields showing the accepted values.
    if ("view" in value) {
      fillProactive(value.view);
      applyProactiveState(value);
    } else {
      fillProactive(value);
    }
  },
  saved: (state) => {
    const active = state?.looksActive ?? looksActive;
    const reason = state?.looksReason ?? looksReason;
    const enabled =
      state?.view?.enabled ?? /** @type {HTMLInputElement} */ ($("p-enabled")).checked;
    // The switch is the user's own choice; it is not a missing-endpoint problem, so it comes
    // first and never carries a reason.
    if (!enabled) {
      return t(
        "settings.proactive.saved-while-off",
        "Proactive settings saved. Proactive looks are off, so they wait until you turn them on.",
      );
    }
    if (!active) {
      return tf(
        t(
          "settings.proactive.saved-not-running",
          "Proactive settings saved. Looks cannot run yet: {reason}",
        ),
        { reason: looksReasonText(reason) },
      );
    }
    return t("settings.proactive.saved", "Proactive settings saved and in effect.");
  },
});

usageForm = UI.form({
  name: "usage",
  root: $("usage-kept"),
  read: usageRuleInputFromForm,
  save: (input) => invoke("save_usage_rules", { input }),
  apply: fillUsageRules,
  saved: () =>
    t(
      "settings.usage.saved",
      "Usage settings saved. Keeping totals on disk takes effect from the next launch.",
    ),
  afterSave: loadUsage,
});

/**
 * One Advanced card's form. The save carries only the group this card shows; the returned state
 * is written back into this card only, so another card's draft survives a save here. Marks use
 * the whole page as their root, so a whole-set refusal names and focuses the field on whichever
 * card owns it.
 * @param {{ name: string, card: string, read: () => Record<string, any>,
 *   apply: (state: AdvancedState) => void,
 *   beforeSave?: () => RuleViolation[],
 *   saved?: () => string }} options
 */
function advancedCardForm(options) {
  const form = UI.form({
    name: options.name,
    root: $(options.card),
    read: options.read,
    save: (patch) => {
      if (!advancedView) {
        throw new Error(t("settings.advanced.not-loaded", "Advanced values are not loaded yet."));
      }
      return invoke("save_advanced_patch", { patch });
    },
    apply: (state) => {
      advancedView = state;
      options.apply(state);
    },
    beforeSave: options.beforeSave,
    violationRoots: [$("page-advanced")],
    // Most groups feed the look loop or its sessions, so when the connected agent cannot answer a
    // look they wait. A card whose value is already live (App classes feeds the next ask) passes
    // its own message instead.
    saved:
      options.saved ??
      (() =>
        looksActive
          ? t("settings.advanced.saved", "Advanced settings saved and in effect.")
          : tf(
              t(
                "settings.advanced.saved-not-running",
                "Advanced settings saved. They take effect once a look can run: {reason}",
              ),
              { reason: looksReasonText(looksReason) },
            )),
  });
  advancedForms.push(form);
}

advancedCardForm({
  name: "adv-budgets",
  card: "adv-budgets-card",
  read: () => ({ budgets: advancedValues(advancedView?.budgets) }),
  apply: (state) => renderAdvancedFields("adv-budgets", state.budgets),
  beforeSave: () => advancedProblems(advancedView?.budgets),
});

advancedCardForm({
  name: "adv-debounce",
  card: "adv-debounce-card",
  read: () => ({ debounce: advancedValues(advancedView?.debounce) }),
  apply: (state) => renderAdvancedFields("adv-debounce", state.debounce),
  beforeSave: () => advancedProblems(advancedView?.debounce),
});

advancedCardForm({
  name: "adv-activation",
  card: "adv-activation-card",
  read: activationDraft,
  apply: (state) => renderActivation(state.activation),
});

advancedCardForm({
  name: "adv-persona",
  card: "adv-persona-card",
  read: () => {
    const persona = advancedView?.persona?.[0];
    if (!persona) return {};
    const input = /** @type {HTMLInputElement | null} */ (
      document.getElementById(`adv-${persona.key}`)
    );
    return input ? { personaComments: wholeNumber(input.value) } : {};
  },
  apply: (state) => renderAdvancedFields("adv-persona", state.persona),
  beforeSave: () => advancedProblems(advancedView?.persona),
});

languageControl = UI.instant({
  control: languageSelect,
  run: (value) => invoke("set_language", { language: value }),
  after: () => refresh(),
  status: $("general-status"),
  saved: () =>
    $("relaunch-row").hidden
      ? t("settings.general.saved", "Language saved.")
      : t("settings.general.saved-needs-relaunch", "Language saved. Relaunch Tweakie to apply it."),
});

defaultModeControl = UI.instant({
  control: defaultModeSelect,
  run: (mode) => invoke("set_default_mode", { mode }),
  after: () => refresh(),
  status: $("default-mode-status"),
  saved: () => t("settings.model.default-mode.saved", "New conversations will use this mode."),
});

agentControl = UI.instant({
  control: agentSelect,
  run: async (value) => {
    await invoke("set_agent", { agent: value });
    apiKey.value = "";
    // A key typed for the old agent is not saved for the new one. Both snapshots are reset too:
    // otherwise a key saved moments ago (or typed and cleared) could make the empty field, or
    // the same key typed again, look already saved.
    apiForm?.discard();
    // A new agent redraws its own endpoint hints, so a draft is discarded with the old agent.
    modelForm?.discard();
  },
  after: async (_result, value) => {
    await refresh();
    showStatus("connection-status", "", "muted");
    testButton.disabled = false;
    if (value === "claude-code") checkClaudeCode();
  },
  status: $("model-status"),
  saved: () => "",
});

recordControl = UI.instant({
  control: recordActivity,
  run: (enabled) => invoke("set_record_activity", { enabled }),
  after: () => refresh(),
  status: $("record-status"),
  saved: () => "",
});

// The same setting as the Activity switch, offered where its absence blocks looks.
proactiveRecordControl = UI.instant({
  control: /** @type {HTMLInputElement} */ ($("p-record-activity")),
  run: (enabled) => invoke("set_record_activity", { enabled }),
  after: () => refresh(),
  status: $("p-record-status"),
  saved: () => "",
});

rememberControl = UI.instant({
  control: rememberText,
  run: (enabled) => invoke("set_remember_text", { enabled }),
  after: () => refresh(),
  status: $("remember-status"),
  saved: () => "",
});

hotkeyControl = UI.instant({
  control: hotkeySelect,
  run: (hotkey) => invoke("set_hotkey", { hotkey }),
  after: () => refresh(),
  status: $("hotkey-status"),
  saved: () => "",
});

// The page-text memory has one owner and one save path: this Activity card. The Proactive page
// no longer shows these values, so no other form has to adopt or mirror them.
pageTextForm = UI.form({
  name: "page-text",
  root: $("remember-text-card"),
  read: () => patchFromControls($("remember-text-card")),
  save: (patch) => invoke("save_proactive_patch", { patch }),
  apply: (/** @type {ProactiveState | ProactiveSettings} */ value) => {
    fillFields($("remember-text-card"), "view" in value ? value.view : value);
  },
  saved: () => t("settings.activity.page-text.saved", "Saved. New pages follow these limits."),
});

recentActivityForm = UI.form({
  name: "recent-activity",
  root: $("recent-activity"),
  read: () => patchFromControls($("recent-activity")),
  save: (patch) => invoke("save_proactive_patch", { patch }),
  apply: (/** @type {ProactiveState | ProactiveSettings} */ value) => {
    fillFields($("recent-activity"), "view" in value ? value.view : value);
  },
  saved: () => t("settings.activity.recent-activity.saved", "Saved. New asks follow this budget."),
});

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

$("app-refresh").onclick = () => loadRunningApps();
$("grants-refresh").onclick = () => refresh();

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
        ? proactiveOnText(state.looksActive, state.looksReason)
        : t("settings.proactive.off", "Proactive looks are off."),
      "ok",
    );
    renderRecordReminder();
  } catch (e) {
    toggle.checked = !toggle.checked;
    announceSaveError(e);
    showStatus("proactive-status", errorText(e), "error");
  }
};

$("p-consent-yes").onclick = async () => {
  try {
    /** @type {ProactiveState} */
    const state = await invoke("grant_proactive_consent");
    applyProactiveState(state);
    showStatus(
      "proactive-status",
      proactiveOnText(state.looksActive, state.looksReason),
      "ok",
    );
  } catch (e) {
    announceSaveError(e);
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
    announceSaveError(e);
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
    announceSaveError(e);
    showStatus("proactive-status", errorText(e), "error");
  }
};

// Any tuning edit updates the estimate; the form itself owns the dirty state.
for (const event of ["input", "change"]) {
  $("page-proactive").addEventListener(event, (e) => {
    if (/** @type {Element | null} */ (e.target)?.closest("[data-field]")) schedulePreview();
  });
}

// The pace select is a shortcut for the number, not a second copy of the value: it writes the
// field and lets the form's own dirty check and preview see an ordinary edit.
$("p-pace").addEventListener("change", choosePace);
$("p-look-every").addEventListener("input", syncPace);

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
    UI.status(
      status,
      tf(
        t(
          "settings.usage.cleared.tail",
          "{hours}{calls}. This hour's budget starts from 0 again.{issues}",
        ),
        { hours, calls, issues },
      ),
      result.issues.length ? "warn" : "ok",
    );
  } catch (e) {
    UI.status(status, String(e), "error");
  }
};
/**
 * Reload from the one banner. Success is visible as the banner disappearing (or turning into the
 * rejected text); a failed read names its error there instead of hiding it.
 */
async function reloadRules() {
  showStatus("rules-reload-status", t("settings.reloading", "Reloading…"), "muted");
  try {
    await UI.reload(async () => {
      await invoke("reload_rules");
      // Adopt the file here too: a draft must not overwrite what was just reloaded.
      await loadAdvanced(true);
      await refresh();
    });
    // Success needs no message: the banner either disappears or turns into the rejection text.
    showStatus("rules-reload-status", "", "muted");
  } catch (e) {
    $("rules-banner").hidden = false;
    showStatus("rules-reload-status", errorText(e), "error");
  }
}

$("rules-reload").onclick = () => reloadRules();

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

/** @param {string} id @param {() => void} run */
function onGroupReset(id, run) {
  $(id).onclick = (e) => {
    // The button sits inside a <summary>; without this the click would also fold the group.
    e.preventDefault();
    e.stopPropagation();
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

// The tray toggles recording too; keep the switch in step with it.
listen("recording-changed", () => refresh());
// Coming back to the window re-reads the state, which compares rules.toml's mtime: a hand edit
// made while the window was behind another one shows its Reload hint on arrival.
window.addEventListener("focus", () => refresh());
// A rules save or a hand-edit reload changes what every reader sees; redraw from the state.
listen("rules-changed", () => refresh());
// A refused save can be the first sign that rules.toml changed under the window. Re-reading the
// state reveals the one banner and its Reload; dirty cards keep their own drafts.
window.addEventListener("settings-save-error", () => refresh());

renderFieldMeta();

// A window opened for one flow (the macOS recording notice) arrives as settings.html#activity;
// an unknown id falls back to Model inside showPage.
showPage(location.hash.replace(/^#/, "") || "model");
refresh().then(() => {
  if (agentSelect.value === "claude-code") checkClaudeCode();
  loadRunningApps();
});
