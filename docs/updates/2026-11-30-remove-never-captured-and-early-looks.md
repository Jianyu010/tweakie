- 2026-11-30 — **The never-captured list, app classes and early looks are gone (#417)**.
  Three user-editable surfaces were deleted rather than reinterpreted; each had either no reader
  or several inconsistent ones.
  - **Never-captured list (`privacy.denied-apps`)**. The Access page keeps only the two-state app
    switches; the allowlist is the single app-policy source. `save_privacy_rules`,
    `PrivacyInput`, `PrivacyView`, `PrivacyRules::denied_apps`, the `capture_allowlist`
    subtraction, the Reader `PrivacyPolicy.denied_apps`, the Probe subscriber's deny filter and
    the media-manager deny-list gate are removed. Fail-closed is preserved by passing the decision
    instead of a list: `CapturePolicy` now carries `app_excluded: bool`, which the UI computes
    against the allowlist at sampling time and `probe-cli` computes from
    `CapturePolicySnapshot.allow`; an unidentified or excluded frontmost app still refuses
    ephemeral puts, metadata and Probe evidence, and the metadata privacy test pins the message.
  - **App classes (`apps.visual`)**. The Advanced card and the free-text list are removed, and
    `AppRules` (`AppClass`) is gone from `rules`. The ask path no longer classifies an app, so
    every app takes the text fallback; `visual_app` stays an input to the hunt and the frozen
    `ImageReason::VisualApp` value stays in the contract but is no longer produced from a class
    list.
  - **Early-look triggers (`Dwell`, `IdleReturn`, `SwitchBurst`, `ContentChanged`)**. Only the
    fixed `Interval` trigger remains. `JudgeSchedule` keeps the interval, the cost gates and the
    empty-update suppression; the dwell/idle/burst state, the three threshold keys
    (`proactive.dwell-first-mins`, `proactive.dwell-second-mins`,
    `proactive.idle-return-mins`), their settings fields, i18n and the usage-trigger labels are
    removed, and `UsageTrigger` is now `Hotkey` or `Baseline` only.
  - **Migration**. `RuleSet::from_toml`/`from_json` strip the removed tables and keys before
    deserialization, so an existing `rules.toml` or JSON rules file still loads every setting it
    still owns instead of failing `deny_unknown_fields`; the next save rewrites the file without
    them. A test loads a pre-#417 file in both formats and round-trips it.
  - **A deny list that won over a switch stays honoured once.** The old list beat an allow switch,
    so load (and a hand-edit reload) reads `privacy.denied-apps` from the raw file before it is
    stripped, turns those ids off in `settings.json`, and rewrites `rules.toml` without the list
    so the migration runs once: a later re-enable is the user's answer and stays. The Access page
    shows a note naming the apps, kept apart from the rejected-rules banner. A file the loader
    rejects never applied its list and is left alone. Tests cover the match, the one-time rewrite,
    the re-enable, and the rejected file. `capture_key` moved to `common::app_key` so
    `probe-cli`'s freeze and the UI's recorder decide from one normalization.
  - **Wire version**. `PrivacyPolicy.denied_apps` was serialized in `ObserveRequest` and
    `SubscribeRequest`; its removal bumps `PROTOCOL_VERSION` from 2 to 3, so a mixed-version pair
    fails the handshake instead of silently ignoring an older peer's list (spec §6).
  - **Pace floor**. With one interval trigger, `MIN_LOOK_GAP` (600 s) still floors two looks, so
    the "Frequent" preset now says every 10 minutes and the page states the hard floor; the
    custom interval keeps its 60–3600 s range and a shorter value is simply floored at runtime.
  - `docs/specs/2026-11-18-context-supply.md` §2.6 returns to 16 `[proactive]` keys and §4.1
    records that the four extra signals are gone; §4.4, §7.1 and §13 are updated to match.
  - Refs #417.
