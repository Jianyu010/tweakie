// @ts-check
// "Connect your agent", model endpoint, permission checklist and shortcut. Port of SettingsView.swift.

/** @type {any} */
const TAURI = /** @type {any} */ (window).__TAURI__;
const { invoke } = TAURI.core;
const { listen } = TAURI.event;

/**
 * @typedef {{ id: string, title: string }} Choice
 * @typedef {{ id: string, label: string, granted: boolean | null }} PermissionRow
 * @typedef {{ id: string | null, label: string }} ExcludedApp
 * @typedef {{ apps: ExcludedApp[], staleApps: string[] }} DeniedAppsState
 * @typedef {{ id: string, label: string, windows: number | null }} RunningApp
 * @typedef {{ agent: string, agents: Choice[], provider: string | null,
 *   baseUrl: string | null, model: string | null, supportsImages: boolean,
 *   apiKeySaved: boolean, keyFromEnv: boolean, secretNote: string | null, hotkey: string, hotkeys: Choice[],
 *   hotkeyNote: string | null, recordActivity: boolean, recordSupported: boolean,
 *   deniedApps: ExcludedApp[], staleApps: string[], permissions: PermissionRow[],
 *   platform: string }} SettingsState
 */

const $ = (/** @type {string} */ id) => /** @type {HTMLElement} */ (document.getElementById(id));
const agentSelect = /** @type {HTMLSelectElement} */ ($("agent"));
const hotkeySelect = /** @type {HTMLSelectElement} */ ($("hotkey"));
const recordActivity = /** @type {HTMLInputElement} */ ($("record-activity"));
const deniedAppInput = /** @type {HTMLInputElement} */ ($("denied-app-input"));
const runningAppsSelect = /** @type {HTMLSelectElement} */ ($("running-apps"));
const appSearch = /** @type {HTMLInputElement} */ ($("app-search"));
/** @type {ExcludedApp[]} */
let deniedApps = [];
/** @type {string[]} */
let staleApps = [];
/** @type {RunningApp[]} */
let runningApps = [];
/** A save is in flight: ignore another Add/Remove so a stale list cannot overwrite it. */
let savingDeniedApps = false;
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
  recordActivity.checked = s.recordActivity;
  staleApps = s.staleApps;
  if (!savingDeniedApps) renderDeniedApps(s.deniedApps, staleApps);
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

/** @param {ExcludedApp[]} apps @param {string[]} [stale] */
function renderDeniedApps(apps, stale = []) {
  deniedApps = apps;
  const list = $("denied-apps");
  if (apps.length === 0) {
    list.replaceChildren(Object.assign(document.createElement("div"), {
      className: "small muted",
      textContent: "No apps are excluded.",
    }));
    return;
  }
  list.replaceChildren(...apps.map((app) => {
    const row = document.createElement("div");
    row.className = "row";
    const text = document.createElement("div");
    text.className = "deny-entry";
    text.append(Object.assign(document.createElement("span"), { className: "name", textContent: app.label }));
    if (app.id) {
      text.append(Object.assign(document.createElement("span"), { className: "small muted", textContent: app.id }));
    } else {
      text.append(Object.assign(document.createElement("span"), {
        className: "small warn",
        textContent: "Not tied to a running app: matched by this text. Pick the app below to make it exact.",
      }));
    }
    if (app.id && stale.includes(app.id)) {
      text.append(Object.assign(document.createElement("span"), {
        className: "small warn",
        textContent: "This path no longer exists; the entry cannot match an app.",
      }));
    }
    row.append(text);
    const key = app.id ?? app.label;
    const remove = Object.assign(document.createElement("button"), { textContent: "Remove" });
    remove.onclick = () => saveDeniedApps(deniedApps.filter((entry) => (entry.id ?? entry.label) !== key));
    row.append(remove);
    return row;
  }));
}

/** @param {RunningApp[]} apps */
function renderRunningApps(apps) {
  runningApps = apps;
  const query = appSearch.value.trim().toLowerCase();
  const tied = new Set(deniedApps.filter((app) => app.id).map((app) => app.id.toLowerCase()));
  const named = new Set(
    deniedApps.filter((app) => !app.id).map((app) => app.label.trim().toLowerCase()),
  );
  const shown = apps.filter((app) => !query
    || app.label.toLowerCase().includes(query)
    || app.id.toLowerCase().includes(query));
  if (shown.length === 0) {
    runningAppsSelect.replaceChildren(Object.assign(document.createElement("option"), {
      textContent: query ? "No running app matches." : "No apps could be listed.",
      disabled: true,
    }));
    return;
  }
  runningAppsSelect.replaceChildren(...shown.map((app) => {
    const option = document.createElement("option");
    option.value = app.id;
    option.dataset.label = app.label;
    const windows = app.windows == null
      ? ""
      : ` · ${app.windows} window${app.windows === 1 ? "" : "s"}`;
    const already = tied.has(app.id.toLowerCase());
    // A name-only entry keeps its app selectable: picking it is how the entry becomes exact.
    const namedOnly = !already
      && (named.has(app.id.toLowerCase()) || named.has(app.label.toLowerCase()));
    option.disabled = already;
    option.textContent = `${app.label} — ${app.id}${windows}${
      already ? " (excluded)" : namedOnly ? " (name only — pick to tie)" : ""
    }`;
    return option;
  }));
}

async function loadRunningApps() {
  runningAppsSelect.replaceChildren(Object.assign(document.createElement("option"), {
    textContent: "Loading…",
    disabled: true,
  }));
  try {
    renderRunningApps(await invoke("running_apps"));
  } catch (e) {
    renderRunningApps([]);
    const note = $("denied-app-note");
    note.className = "small warn";
    note.textContent = `Could not list running apps: ${e}`;
  }
}

/**
 * What to store for a hand-typed entry: the id of a running app, an executable path, or the text
 * itself, which the backend ties to an app when exactly one running app matches it. A dotted
 * value is not guessed to be a bundle id: on Windows "Notepad.exe" is a name, and a bundle id
 * stored as text still matches by id.
 * @param {string} value
 * @returns {ExcludedApp}
 */
function typedEntry(value) {
  const running = runningApps.find((app) => app.id.toLowerCase() === value.toLowerCase());
  if (running) return { id: running.id, label: running.label };
  if (value.includes("/") || value.includes("\\")) {
    const name = value.split(/[\\/]/).filter(Boolean).pop() ?? value;
    return { id: value, label: name };
  }
  return { id: null, label: value };
}

/** @param {ExcludedApp[]} apps @param {string} submitted */
async function saveDeniedApps(apps, submitted = "") {
  const note = $("denied-app-note");
  note.className = "small muted";
  note.textContent = "";
  if (savingDeniedApps) return;
  savingDeniedApps = true;
  const add = /** @type {HTMLButtonElement} */ ($("denied-app-add"));
  const pick = /** @type {HTMLButtonElement} */ ($("running-app-add"));
  add.disabled = true;
  pick.disabled = true;
  runningAppsSelect.disabled = true;
  for (const button of document.querySelectorAll("#denied-apps button")) {
    /** @type {HTMLButtonElement} */ (button).disabled = true;
  }
  try {
    /** @type {DeniedAppsState} */
    const saved = await invoke("set_denied_apps", { apps });
    staleApps = saved.staleApps;
    renderDeniedApps(saved.apps, staleApps);
    renderRunningApps(runningApps);
    // Keep text typed for the next entry while this save was in flight.
    if (submitted && deniedAppInput.value.trim() === submitted) deniedAppInput.value = "";
  } catch (e) {
    note.className = "small warn";
    note.textContent = String(e);
  } finally {
    savingDeniedApps = false;
    add.disabled = false;
    pick.disabled = false;
    runningAppsSelect.disabled = false;
    for (const button of document.querySelectorAll("#denied-apps button")) {
      /** @type {HTMLButtonElement} */ (button).disabled = false;
    }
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

recordActivity.onchange = async () => {
  await invoke("set_record_activity", { enabled: recordActivity.checked }).catch(alert);
  refresh();
};

$("denied-app-add").onclick = () => {
  const value = deniedAppInput.value.trim();
  if (value) saveDeniedApps([...deniedApps, typedEntry(value)], value);
};

$("running-app-add").onclick = () => {
  const picked = [...runningAppsSelect.selectedOptions]
    .filter((option) => !option.disabled)
    .map((option) => ({ id: option.value, label: option.dataset.label || option.value }));
  if (picked.length === 0) return;
  // Picking makes the exclusion exact: a name-only entry the pick answers (by id or name) is
  // replaced, so its over-matching text does not stay behind the tied id.
  const texts = new Set(picked.flatMap((app) => [app.id.toLowerCase(), app.label.toLowerCase()]));
  const kept = deniedApps.filter((app) => app.id || !texts.has(app.label.trim().toLowerCase()));
  saveDeniedApps([...kept, ...picked]);
};

$("app-refresh").onclick = () => loadRunningApps();
appSearch.oninput = () => renderRunningApps(runningApps);

deniedAppInput.addEventListener("keydown", (event) => {
  // Enter also confirms an IME candidate; only a plain Enter adds the entry.
  if (event.isComposing || event.keyCode === 229) return;
  if (event.key === "Enter") $("denied-app-add").click();
});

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
// The tray toggles recording too; keep the switch in step with it.
listen("recording-changed", () => refresh());

refresh().then(() => {
  if (agentSelect.value === "claude-code") checkClaudeCode();
  loadRunningApps();
});
