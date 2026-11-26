// @ts-check
// Settings presentation components. This file owns the card/row/save vocabulary: one status
// channel, one dirty check, one place that maps rule violations back to fields. It holds no
// application state; settings.js still reads and saves through Tauri commands.

/**
 * @typedef {{ violations?: { key: string, message: string }[] }} SaveError
 * @typedef {(value: any) => void} Apply
 * @typedef {{
 *   name: string,
 *   root: HTMLElement,
 *   read: () => any,
 *   save: (value: any) => Promise<any>,
 *   apply: Apply,
 *   saved?: string | ((value: any) => string),
 *   beforeSave?: () => { key: string, message: string }[],
 *   afterSave?: (value: any) => Promise<void> | void,
 *   isEmpty?: (value: any) => boolean,
 *   violationRoots?: ParentNode[],
 *   rules?: boolean,
 * }} FormOptions
 */

const SettingsUI = (() => {
  /** @type {ReturnType<typeof form>[]} */
  const forms = [];

  /**
   * The one status path. `muted` is the quiet default; the other kinds match the stylesheet.
   * @param {HTMLElement | null} element
   * @param {string} message
   * @param {"muted" | "ok" | "warn" | "error"} [kind]
   */
  function status(element, message, kind = "muted") {
    if (!element) return;
    element.className = kind === "muted" ? "status" : `status ${kind}`;
    element.textContent = message;
  }

  /** @param {unknown} error */
  function errorText(error) {
    if (error && typeof error === "object" && "summary" in error) {
      const summary = /** @type {{ summary?: unknown }} */ (error).summary;
      if (typeof summary === "string") return summary;
    }
    return String(error);
  }

  /**
   * Whether a marked element belongs to `keys`. No `keys` means every key: the whole root.
   * @param {Element} element
   * @param {string[]} [keys]
   */
  function ownsMark(element, keys) {
    if (!keys) return true;
    const key = /** @type {HTMLElement} */ (element).dataset.ruleKey;
    return key != null && keys.includes(key);
  }

  /**
   * Clears the field marks and inline errors inside one or several roots. Roots are separate
   * pages, never nested; `keys` narrows the clear to those rule keys, for a control that owns
   * only part of the pages it marks.
   * @param {ParentNode | ParentNode[]} roots
   * @param {string[]} [keys]
   */
  function clearViolations(roots, keys) {
    for (const input of queryAll(roots, ".invalid")) {
      if (!ownsMark(input, keys)) continue;
      input.classList.remove("invalid");
      input.removeAttribute("aria-invalid");
      const described = (input.getAttribute("aria-describedby") ?? "")
        .split(/\s+/)
        .filter((id) => id && !id.startsWith("settings-error-"));
      if (described.length) input.setAttribute("aria-describedby", described.join(" "));
      else input.removeAttribute("aria-describedby");
    }
    for (const hint of queryAll(roots, ".field-error")) {
      if (ownsMark(hint, keys)) hint.remove();
    }
  }

  /**
   * `querySelectorAll` over one root or several, in the given order. The order is what decides
   * where a violation shared by two pages is focused: the page the user acted on comes first.
   * @param {ParentNode | ParentNode[]} roots
   * @param {string} selector
   * @returns {Element[]}
   */
  function queryAll(roots, selector) {
    const list = Array.isArray(roots) ? roots : [roots];
    return list.flatMap((root) => [...root.querySelectorAll(selector)]);
  }

  /**
   * Marks every field that a rule save named, opens its disclosure and focuses the first one.
   * The mapping is the field's own `data-rule-key`; no page keeps a key → id table. The first
   * match across the roots, in the order given, is focused and scrolled to.
   * @param {SaveError | unknown} error
   * @param {ParentNode | ParentNode[]} roots
   * @param {boolean} [quiet] Mark fields only; a live preview must not steal focus or unfold.
   * @param {string[]} [keys] Mark only these rule keys; a control that owns part of the pages.
   */
  function violations(error, roots, quiet = false, keys) {
    clearViolations(roots, keys);
    /** @type {{ key: string, message: string }[]} */
    let list =
      error && typeof error === "object" && "violations" in error
        ? /** @type {SaveError} */ (error).violations ?? []
        : [];
    if (keys) list = list.filter((violation) => keys.includes(violation.key));
    /** @type {HTMLElement | null} */
    let first = null;
    let hintIndex = 0;
    for (const violation of list) {
      for (const target of queryAll(
        roots,
        /** @type {string} */ (`[data-rule-key="${violation.key}"]`),
      )) {
        const input = /** @type {HTMLElement} */ (target);
        input.classList.add("invalid");
        input.setAttribute("aria-invalid", "true");
        const hint = document.createElement("div");
        hint.className = "field-error";
        // The hint carries its key like the field does, so a later partial clear can leave it.
        hint.dataset.ruleKey = violation.key;
        // One rule key can name more than one control (a value shown on two pages); each hint
        // still needs its own id so `aria-describedby` points at the right message.
        hint.id = `settings-error-${hintIndex++}-${violation.key.replace(/[^a-z0-9-]/gi, "-")}`;
        hint.textContent = violation.message;
        const described = (input.getAttribute("aria-describedby") ?? "").split(/\s+/).filter(Boolean);
        described.push(hint.id);
        input.setAttribute("aria-describedby", described.join(" "));
        (input.closest(".field") ?? input.closest("[data-field-wrap]") ?? input.parentElement)?.append(hint);
        if (quiet) continue;
        /** @type {HTMLDetailsElement | null} */ (input.closest("details"))?.setAttribute("open", "");
        first ??= input;
      }
    }
    if (first) {
      first.focus({ preventScroll: true });
      first.scrollIntoView({ block: "nearest" });
    }
    return list.length;
  }

  /**
   * One card (or page) form. Dirty means the current values differ from the last applied
   * snapshot. A background refresh is ignored while dirty, so it cannot replace a draft.
   * @param {FormOptions} options
   */
  function form(options) {
    const saveButton = /** @type {HTMLButtonElement | null} */ (
      options.root.querySelector("[data-save]")
    );
    const statusElement = /** @type {HTMLElement | null} */ (
      options.root.querySelector("[data-status]")
    );
    const stateElement = /** @type {HTMLElement | null} */ (
      options.root.querySelector("[data-form-state]")
    );
    // One value can be shown on more than one page (the settle seconds today). Marks follow the
    // value, so a refusal on either page highlights every entry and a success clears them all;
    // fields, status and Save still stay inside the card's own root, and marks on unrelated cards
    // are never touched. The caller lists its own page first, so its field is the one focused.
    const violationRoots = options.violationRoots ?? [options.root];
    let applied = JSON.stringify(options.read());
    let saving = false;

    // A form may know that one of its values means "nothing to save" (an empty API-key field).
    // Such a draft is never dirty, so clearing it after a save cannot leave Save enabled with
    // nothing valid to send.
    const dirty = () => {
      const value = options.read();
      if (options.isEmpty?.(value)) return false;
      return JSON.stringify(value) !== applied;
    };

    function sync() {
      const changed = dirty();
      options.root.classList.toggle("is-dirty", changed);
      if (saveButton) saveButton.disabled = saving || !changed;
      if (stateElement) {
        stateElement.textContent = saving
          ? t("settings.saving", "Saving…")
          : changed
            ? t("settings.form.unsaved", "Unsaved changes")
            : "";
      }
    }

    async function submit() {
      if (saving) return;
      clearViolations(violationRoots);
      const problems = options.beforeSave?.() ?? [];
      if (problems.length > 0) {
        violations({ violations: problems }, violationRoots);
        status(
          statusElement,
          t("settings.advanced.fix-fields", "Fix the highlighted fields."),
          "error",
        );
        return;
      }
      if (!dirty()) return;
      saving = true;
      sync();
      status(statusElement, t("settings.saving", "Saving…"), "muted");
      const sent = JSON.stringify(options.read());
      let result;
      try {
        result = await options.save(options.read());
      } catch (error) {
        saving = false;
        sync();
        violations(error, violationRoots);
        status(
          statusElement,
          tf(t("settings.form.save-failed", "Could not save: {error}"), { error: errorText(error) }),
          "error",
        );
        return;
      }
      // Edits made while the command ran are a newer draft: applying the server state now
      // would replace them and mark them clean. Keep them, and treat the sent values as saved.
      const editedMeanwhile = JSON.stringify(options.read()) !== sent;
      if (!editedMeanwhile) {
        // Tauri commands that return nothing arrive as null; only a real state is applied.
        if (result != null) options.apply(result);
        applied = JSON.stringify(options.read());
      } else {
        applied = sent;
      }
      saving = false;
      const saved = options.saved;
      const message = typeof saved === "function" ? saved(result) : (saved ?? "");
      status(statusElement, message, "ok");
      sync();
      // The save succeeded; a failed follow-up read must not be reported as a failed save.
      try {
        await options.afterSave?.(result);
      } catch (error) {
        status(
          statusElement,
          tf(t("settings.form.refresh-failed", "Saved, but refreshing failed: {error}"), {
            error: errorText(error),
          }),
          "warn",
        );
      }
      sync();
    }

    // Only fields marked `data-field` make the form dirty. Immediate controls (a switch that
    // saves itself, an action button) live in the same card without pretending to be drafts.
    for (const event of ["input", "change"]) {
      options.root.addEventListener(event, (e) => {
        if (/** @type {Element | null} */ (e.target)?.closest("[data-field]")) sync();
      });
    }
    options.root.addEventListener("keydown", (e) => {
      const target = /** @type {HTMLElement} */ (e.target);
      if (e.key !== "Enter" || e.isComposing) return;
      if (target.tagName === "TEXTAREA" || !target.closest("[data-field]")) return;
      e.preventDefault();
      submit();
    });
    saveButton?.addEventListener("click", submit);

    const controller = {
      name: options.name,
      root: options.root,
      /** Whether the form edits `rules.toml`; only those drafts block a rules reload. */
      rules: options.rules ?? true,
      /** Applies server state while clean, or on `force` after a confirmed reload. */
      refresh(value, force = false) {
        if (!force && dirty()) return false;
        options.apply(value);
        applied = JSON.stringify(options.read());
        sync();
        return true;
      },
      /** Marks the current DOM as the applied state. Used after a confirmed reload. */
      discard() {
        applied = JSON.stringify(options.read());
        sync();
      },
      /**
       * Re-baselines the fields `patch` names, keeping every other draft. For a value another
       * control on another page saved: the caller has already written it into the DOM, and a
       * full refresh is a no-op while this form is dirty. A patch shaped like the form's own
       * value (a save group such as `{ memory: { ... } }`) merges one level, so the group's
       * other fields keep the values that were last saved instead of being re-baselined too.
       * @param {Record<string, any>} patch
       */
      adopt(patch) {
        if (applied == null) return;
        /** @param {unknown} value */
        const record = (value) =>
          typeof value === "object" && value !== null && !Array.isArray(value);
        const base = JSON.parse(/** @type {string} */ (applied));
        for (const [key, value] of Object.entries(patch)) {
          base[key] =
            record(value) && record(base[key]) ? { ...base[key], ...value } : value;
        }
        applied = JSON.stringify(base);
        sync();
      },
      /** A failed reload must leave the draft visibly unsaved rather than silently accepted. */
      invalidate() {
        applied = null;
        sync();
      },
      isDirty: dirty,
      save: submit,
    };
    forms.push(controller);
    sync();
    return controller;
  }

  /**
   * An immediate control (switch/select): disabled in flight, one status line, revert on error.
   * @param {{
   *   control: HTMLInputElement | HTMLSelectElement,
   *   run: (value: any) => Promise<any>,
   *   status: HTMLElement | null,
   *   saved?: string | ((value: any) => string),
   *   after?: (result: any, value: any) => Promise<void> | void,
   *   root?: ParentNode | ParentNode[],
   *   keys?: string[],
   *   revertOnError?: boolean,
   * }} options
   *
   * `keys` narrows violation marking to those rule keys when the control owns only part of the
   * pages in `root`. `revertOnError: false` keeps a rejected number as typed, so the inline
   * message describes the value the user can still see and correct.
   */
  function instant(options) {
    const { control } = options;
    const read = () =>
      control instanceof HTMLInputElement && control.type === "checkbox"
        ? control.checked
        : control.value;
    const apply = (value) => {
      if (control instanceof HTMLInputElement && control.type === "checkbox") {
        control.checked = Boolean(value);
      } else {
        control.value = String(value);
      }
    };
    let applied = read();
    control.addEventListener("change", async () => {
      const next = read();
      control.disabled = true;
      status(
        options.status,
        t("settings.saving", "Saving…"),
        "muted",
      );
      let result;
      try {
        result = await options.run(next);
      } catch (error) {
        if (options.revertOnError ?? true) apply(applied);
        if (options.root) violations(error, options.root, false, options.keys);
        status(options.status, errorText(error), "error");
        control.disabled = false;
        return;
      }
      // The command succeeded: the control keeps its new value even if the follow-up read
      // fails, so a refresh error cannot make a saved change look reverted.
      applied = read();
      if (options.root) clearViolations(options.root, options.keys);
      try {
        await options.after?.(result, next);
        // `after` may write the server's accepted value back into the control.
        applied = read();
        // The saved message can depend on refreshed state (for example, whether a relaunch is
        // now offered), so it is written only after `after` has run.
        const saved = options.saved;
        status(options.status, typeof saved === "function" ? saved(next) : (saved ?? ""), "ok");
      } catch (error) {
        status(
          options.status,
          tf(t("settings.form.refresh-failed", "Saved, but refreshing failed: {error}"), {
            error: errorText(error),
          }),
          "warn",
        );
      } finally {
        control.disabled = false;
      }
    });
    return {
      /** Applies server state only while the control still shows its last saved value. */
      refresh(value) {
        if (read() !== applied) return false;
        apply(value);
        applied = read();
        return true;
      },
      /** After filling a dynamic select, treat the shown option as the last saved value. */
      adopt() {
        applied = read();
      },
    };
  }

  /**
   * Runs a rules reload. A draft would be replaced by the file without being saved, so the user
   * is asked before anything is discarded; a declined reload leaves every draft untouched.
   * @param {() => Promise<void>} run
   */
  async function reload(run) {
    // Only rule-backed drafts are replaced by the file. The model endpoint and API key live in
    // `settings.json`; discarding them here would leave a typed key visible but unsaveable.
    const drafts = forms.filter((f) => f.rules && f.isDirty());
    if (
      drafts.length > 0 &&
      !window.confirm(
        t(
          "settings.reload-discard",
          "Reloading rules.toml discards your unsaved changes. Continue?",
        ),
      )
    ) {
      return false;
    }
    for (const draft of drafts) draft.discard();
    try {
      await run();
    } catch (error) {
      for (const draft of drafts) draft.invalidate();
      throw error;
    }
    return true;
  }

  return { status, form, instant, violations, clearViolations, reload };
})();
