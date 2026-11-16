// @ts-check
// "Connect your agent", model endpoint, permission checklist and shortcut. Port of SettingsView.swift.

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
 *   hotkeyNote: string | null, companionEnabled: boolean, recordActivity: boolean, recordSupported: boolean,
 *   allowedApps: AllowedApp[], staleApps: string[], permissions: PermissionRow[],
 *   platform: string }} SettingsState
 */

const $ = (/** @type {string} */ id) => /** @type {HTMLElement} */ (document.getElementById(id));
const agentSelect = /** @type {HTMLSelectElement} */ ($("agent"));
const hotkeySelect = /** @type {HTMLSelectElement} */ ($("hotkey"));
const companionEnabled = /** @type {HTMLInputElement} */ ($("companion-enabled"));
const recordActivity = /** @type {HTMLInputElement} */ ($("record-activity"));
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

/** @param {string} id @param {string} text @param {"muted" | "ok" | "warn" | "error"} kind */
function showStatus(id, text, kind = "muted") {
  const element = $(id);
  element.className = `small ${kind}`;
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
    ? "The API root, usually ending in /v1. Leave blank for https://api.openai.com/v1. Use https:// unless the endpoint is on this machine."
    : claudeCode
      ? "Claude Code's ANTHROPIC_BASE_URL. Leave blank for https://api.anthropic.com. A gateway gets the key as a bearer token (ANTHROPIC_AUTH_TOKEN)."
      : "Leave blank for https://api.anthropic.com. Use https:// unless the endpoint is on this machine.";
  apiKey.placeholder = openai ? "API key (optional for local endpoints)" : claudeCode ? "API key or auth token" : "Anthropic API key";
  $("api-key-hint").textContent = claudeCode
    ? "Saved in the OS credential store, never in settings, and passed only to the Claude Code CLI that Tweakie starts."
    : `Saved in the OS credential store, never in settings. ${openai ? "OPENAI_API_KEY" : "ANTHROPIC_API_KEY"} is used only when no key is saved here.`;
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
    showStatus("api-status", "A key is saved in secure storage. The field stays empty for safety.", "muted");
  } else if (s.keyFromEnv) {
    const name = s.agent === "openai-compatible" ? "OPENAI_API_KEY" : "ANTHROPIC_API_KEY / ANTHROPIC_AUTH_TOKEN";
    showStatus("api-status", `Using ${name} from the environment. Save a key here to stop depending on the shell.`, "muted");
  } else if (s.agent === "openai-compatible") {
    showStatus("api-status", "No key saved (fine for a local endpoint).", "muted");
  } else {
    showStatus("api-status", "No key saved — enter one below and click Save key.", "warn");
  }
}

/** @param {SettingsState} s */
function providerNote(s) {
  if (s.provider) return `✓ Ready: ${s.provider}`;
  if (s.agent === "claude-code") return "Claude Code is not available.";
  if (s.agent === "claude-code-api-key") {
    return s.apiKeySaved
      ? "Claude Code CLI not found. Install it from claude.com/claude-code."
      : "Enter the API key above and click Save key.";
  }
  if (s.agent === "anthropic-api" && !s.apiKeySaved && !s.keyFromEnv) {
    return "Anthropic API needs an API key. Enter it above and click Save key.";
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
  companionEnabled.checked = s.companionEnabled;
  recordActivity.checked = s.recordActivity;
  if (!savingAllowedApps) {
    allowedApps = s.allowedApps;
    staleApps = s.staleApps;
    renderAllowedApps();
  }
  // The screen-access prompt is macOS's; other platforms don't ask.
  const mac = s.platform === "macOS";
  $("record-mac").hidden = !mac;
  $("record-prompt").hidden = !(mac && s.recordActivity);
  $("recent-activity").hidden = !s.recordSupported;
  $("claude-code").hidden = s.agent !== "claude-code";
  $("api").hidden = !isApiAgent(s.agent);
  keySaved = s.apiKeySaved;
  if (isApiAgent(s.agent)) {
    fillModelFields(s);
    renderSecretStatus(s);
  }

  const provider = $("provider");
  provider.className = s.provider ? "small ok" : "small warn";
  provider.textContent = providerNote(s);

  const note = $("hotkey-note");
  note.hidden = !s.hotkeyNote;
  note.textContent = s.hotkeyNote ? `${s.hotkeyNote}. Use the tray menu, or pick a different shortcut.` : "";

  renderPermissions(s);
}

/** @param {SettingsState} s */
function renderPermissions(s) {
  const list = $("permissions");
  if (s.permissions.length === 0) {
    list.replaceChildren(Object.assign(document.createElement("div"), {
      className: "small muted",
      textContent: `The ${s.platform} driver doesn't report permissions yet.`,
    }));
    return;
  }
  list.replaceChildren(...s.permissions.map((p) => {
    const row = document.createElement("div");
    row.className = "row perm";
    const mark = p.granted === true ? "✓" : p.granted === false ? "!" : "?";
    const icon = Object.assign(document.createElement("span"), { textContent: mark, className: p.granted ? "ok" : "warn" });
    row.append(icon, Object.assign(document.createElement("span"), { className: "name", textContent: p.label }));
    if (p.granted !== true) {
      const grant = Object.assign(document.createElement("button"), { textContent: "Grant…" });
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

function renderAllowedApps() {
  const allowed = new Set(allowedApps.map((app) => appKey(app.id)));
  const stale = new Set(staleApps.map(appKey));
  const rows = appAccessRows();
  const list = $("allowed-apps");
  /** @type {HTMLButtonElement} */ ($("app-refresh")).disabled = savingAllowedApps;
  if (rows.length === 0) {
    list.replaceChildren(Object.assign(document.createElement("div"), {
      className: "small muted",
      textContent: "No running apps to show. Open an app, then click Refresh apps.",
    }));
    return;
  }
  list.replaceChildren(...rows.map((app) => {
    const row = document.createElement("div");
    row.className = "row";
    const text = document.createElement("div");
    text.className = "app-access-entry";
    text.append(Object.assign(document.createElement("span"), {
      className: "name",
      textContent: app.label,
    }));
    const status = app.running
      ? app.windows == null ? "" : `${app.windows} window${app.windows === 1 ? "" : "s"}`
      : runningAppsKnown ? "Not running" : "Running status unavailable";
    if (status) {
      text.append(Object.assign(document.createElement("span"), { className: "small muted", textContent: status }));
    }
    text.append(Object.assign(document.createElement("span"), { className: "small muted", textContent: app.id }));
    if (stale.has(appKey(app.id))) {
      text.append(Object.assign(document.createElement("span"), {
        className: "small warn",
        textContent: "This path no longer exists. Turn access off, then enable the app's new path if it reappears.",
      }));
    }
    const toggle = document.createElement("input");
    toggle.type = "checkbox";
    toggle.className = "app-switch";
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
  note.className = "small muted";
  note.textContent = "Loading running apps…";
  try {
    runningApps = await invoke("running_apps");
    runningAppsKnown = true;
    note.textContent = "";
  } catch (e) {
    runningApps = [];
    runningAppsKnown = false;
    note.className = "small warn";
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
  note.className = "small muted";
  note.textContent = "";
  renderAllowedApps();
  try {
    /** @type {AllowedAppsState} */
    const saved = await invoke("set_allowed_apps", { apps: allowedApps });
    allowedApps = saved.apps;
    staleApps = saved.staleApps;
  } catch (e) {
    allowedApps = previous;
    note.className = "small warn";
    note.textContent = String(e);
  } finally {
    savingAllowedApps = false;
    renderAllowedApps();
  }
}

async function checkClaudeCode() {
  $("cc-status").textContent = "Checking…";
  $("cc-status").textContent = await invoke("claude_code_status");
}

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

companionEnabled.onchange = async () => {
  await invoke("set_companion_enabled", { enabled: companionEnabled.checked }).catch(alert);
  refresh();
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

$("cc-recheck").onclick = checkClaudeCode;
$("perm-recheck").onclick = refresh;
// The tray toggles recording and companion too; keep the switches in step with it.
listen("recording-changed", () => refresh());
listen("companion-changed", () => refresh());

refresh().then(() => {
  if (agentSelect.value === "claude-code") checkClaudeCode();
  loadRunningApps();
});
