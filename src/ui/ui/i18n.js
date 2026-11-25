// @ts-check
// Interface language for the pages. The Rust side injects `window.__TWEAKIE_I18N` before any
// page script runs: `{lang, locale, messages}`. English is the source language, so `t()` falls
// back to the English the page just passed; Chinese comes from the injected catalog.
//
// Static markup carries `data-i18n`, `data-i18n-title`, `data-i18n-aria-label`,
// `data-i18n-placeholder` and `data-i18n-alt`; `applyI18n()` fills them at load. Dynamic text
// calls `t(key, english)`, `tn(key, count, one, many)` or `tf(template, params)`.

/** @type {any} */
const I18N = (/** @type {any} */ (window)).__TWEAKIE_I18N ?? { lang: "en", locale: "en", messages: {} };
/** @type {Record<string, string>} */
const I18N_MESSAGES = I18N.messages ?? {};
/** BCP 47 tag for `Intl` (dates, numbers, relative times). */
const I18N_LOCALE = I18N.locale ?? "en";

document.documentElement.lang = I18N.lang ?? "en";

/**
 * The string for `key` in the interface language, else the English source text.
 * @param {string} key @param {string} fallback
 */
function t(key, fallback) {
  const text = I18N_MESSAGES[key];
  return text === undefined ? fallback : text;
}

/**
 * A counted noun. English picks singular or plural; a catalog entry uses one form and may
 * contain `{count}`.
 * @param {string} key @param {number} count @param {string} one @param {string} many
 */
function tn(key, count, one, many) {
  const text = I18N_MESSAGES[key];
  if (text === undefined) return count === 1 ? one : many;
  return text.replaceAll("{count}", String(count));
}

/**
 * Fills `{name}` placeholders; unknown names are left as written.
 * @param {string} template @param {Record<string, string | number>} [params]
 */
function tf(template, params = {}) {
  return template.replace(/\{(\w+)\}/g, (whole, name) =>
    Object.prototype.hasOwnProperty.call(params, name) ? String(params[name]) : whole);
}

/**
 * Fills the keyed attributes. Runs once at load, before the page script can draw live state.
 * @param {ParentNode} [root]
 */
function applyI18n(root = document) {
  for (const element of root.querySelectorAll("[data-i18n]")) {
    const text = I18N_MESSAGES[element.getAttribute("data-i18n") ?? ""];
    if (text !== undefined) element.textContent = text;
  }
  for (const [attribute, data] of [
    ["title", "data-i18n-title"],
    ["aria-label", "data-i18n-aria-label"],
    ["placeholder", "data-i18n-placeholder"],
    ["alt", "data-i18n-alt"],
  ]) {
    for (const element of root.querySelectorAll(`[${data}]`)) {
      const text = I18N_MESSAGES[element.getAttribute(data) ?? ""];
      if (text !== undefined) element.setAttribute(attribute, text);
    }
  }
}

// Each page loads this after the markup it keys, so translate before the page script draws live
// state into the same elements. A copy placed in <head> has to wait for the body instead.
if (document.body) applyI18n();
else document.addEventListener("DOMContentLoaded", () => applyI18n());
