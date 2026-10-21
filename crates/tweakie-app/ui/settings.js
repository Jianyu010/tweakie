// @ts-check
// "Connect your agent", permission checklist and shortcut. Port of SettingsView.swift.

/** @type {any} */
const TAURI = /** @type {any} */ (window).__TAURI__;
const { invoke } = TAURI.core;

/**
 * @typedef {{ id: string, title: string }} Choice
 * @typedef {{ id: string, label: string, granted: boolean | null }} PermissionRow
 * @typedef {{ agent: string, agents: Choice[], provider: string | null, apiKeySaved: boolean,
 *   secretNote: string | null, hotkey: string, hotkeys: Choice[], hotkeyNote: string | null,
 *   permissions: PermissionRow[], platform: string }} SettingsState
 */

const $ = (/** @type {string} */ id) => /** @type {HTMLElement} */ (document.getElementById(id));
const agentSelect = /** @type {HTMLSelectElement} */ ($("agent"));
const hotkeySelect = /** @type {HTMLSelectElement} */ ($("hotkey"));
const apiKey = /** @type {HTMLInputElement} */ ($("api-key"));

/** @param {HTMLSelectElement} select @param {Choice[]} choices @param {string} value */
function fill(select, choices, value) {
  select.replaceChildren(...choices.map((c) => new Option(c.title, c.id, false, c.id === value)));
}

async function refresh() {
  /** @type {SettingsState} */
  const s = await invoke("settings_state");
  fill(agentSelect, s.agents, s.agent);
  fill(hotkeySelect, s.hotkeys, s.hotkey);
  $("claude-code").hidden = s.agent !== "claude-code";
  $("api").hidden = s.agent !== "anthropic-api";

  const apiStatus = $("api-status");
  if (s.secretNote) {
    apiStatus.className = "small warn";
    apiStatus.textContent = `Secure storage unavailable (${s.secretNote}). Set ANTHROPIC_API_KEY before launching instead.`;
  } else {
    apiStatus.className = "small muted";
    apiStatus.textContent = s.apiKeySaved ? "A key is saved in secure storage." : "";
  }

  const provider = $("provider");
  provider.className = s.provider ? "small ok" : "small warn";
  provider.textContent = s.provider ? `✓ Ready: ${s.provider}` : "Not connected yet.";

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

async function checkClaudeCode() {
  $("cc-status").textContent = "Checking…";
  $("cc-status").textContent = await invoke("claude_code_status");
}

agentSelect.onchange = async () => {
  await invoke("set_agent", { agent: agentSelect.value }).catch(alert);
  await refresh();
  if (agentSelect.value === "claude-code") checkClaudeCode();
};
hotkeySelect.onchange = async () => {
  await invoke("set_hotkey", { hotkey: hotkeySelect.value }).catch(alert);
  refresh();
};
$("api-save").onclick = async () => {
  const key = apiKey.value.trim();
  if (!key) return;
  try {
    await invoke("save_api_key", { key });
    apiKey.value = "";
  } catch (e) {
    $("api-status").className = "small error";
    $("api-status").textContent = String(e);
    return;
  }
  refresh();
};
$("cc-recheck").onclick = checkClaudeCode;
$("perm-recheck").onclick = refresh;

refresh().then(checkClaudeCode);
