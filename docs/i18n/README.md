# Interface localization

[Documentation updates](../UPDATES.md)

Status: **Implemented** (#377). The English source and the Simplified Chinese catalog are in
place; the checks below run in `make check`.

## How it works

English is the source language and stays inline where the interface is written. A string gets a
key, and every page and Rust surface builds the same key with the English text as its fallback:

- HTML: `data-i18n` for text, and `data-i18n-title`, `data-i18n-aria-label`,
  `data-i18n-placeholder`, `data-i18n-alt` for attributes.
- Page scripts: `t(key, english)`, `tn(key, count, one, many)` for counted nouns, and `tf(template,
  params)` for `{name}` placeholders.
- Rust (`src/ui`): `tr(key, english)` and `fill(template, &[(name, value)])`.

The flat catalog is [src/ui/ui/i18n/zh-Hans.json](../../src/ui/ui/i18n/zh-Hans.json). The Rust
runtime reads it at startup and injects `window.__TWEAKIE_I18N` into every webview before the page
scripts run, so the first paint already uses the chosen language and no request or flash is needed.
Page scripts read the injected `messages` and `locale` (`en` or `zh-CN`) through `i18n.js`.

`Settings → General → Language` offers **Follow system**, **English**, and **简体中文** and saves the
choice as `language` in `settings.json`. The setting is resolved once per process; a change shows a
relaunch row and applies after Tweakie restarts. Follow-system detection uses the Windows UI
language and the macOS preferred-language list; a POSIX locale is the last resort. Every Chinese
variant (`zh`, `zh-Hant`, `zh-TW`, `zh-HK`, `zh-MO` as well as `zh-Hans`) selects the one Chinese
interface, and an unknown saved value falls back to Follow system instead of invalidating the rest
of `settings.json`.

## Adding or changing strings

1. Write the English text inline and give it a key in the matching namespace (`panel.*`,
   `settings.*`, `tray.*`, `error.*`, …). Use lowercase words separated by `.` or `-`; never reuse a
   key for different text.
2. Add the Simplified Chinese value to `zh-Hans.json`. Keep every `{placeholder}` exactly as it is
   in the English source; `tn` keys always use `{count}`.
3. Run `make i18n` (or `python3 scripts/ci_i18n.py`; on Windows without `python3`,
   `py -3.12 scripts/ci_i18n.py`).

The check fails on a missing translation, an orphan key, placeholder drift, a repeated key,
different English text for one key, an empty value, visible HTML text or a visible
`title`/`aria-label`/`placeholder`/`alt` attribute without a key, or a page script painting a
literal into `textContent`, `title` or another visible field instead of calling `t`/`tn`/`tf`
(including the `Object.assign(el, { textContent: "…" })` form). Only the brand `Tweakie`, bare
symbols, numbers and URLs may stay unkeyed. `scripts/tests/test_ci_i18n.py` covers the check
itself.

Do not add a second language by copying the page markup. Add a catalog beside `zh-Hans.json`, add
the language to `LanguageSetting`/`Language`, and keep the English fallback inline — that is what
makes every new string impossible to ship untranslated.

## Translation style (信达雅)

- **信 (faithful)**: keep the meaning, the safety and privacy claims, every number, every
  placeholder, and the difference between “never”, “when the text is thin”, and “always”. Do not
  soften a refusal or widen a permission.
- **达 (fluent)**: write Chinese that a desktop-app user would expect. Prefer short verbs and
  active voice; do not follow English word order. Split long English sentences at semicolons.
- **雅 (elegant)**: the cat may sound warm and light, but settings that talk about capture,
  keys and money stay plain and precise. Avoid bureaucratic wording and unnecessary “的”.
- Use full-width Chinese punctuation (`，。：；（）——“”`) and half-width characters inside code,
  paths, shortcuts and product names. Put a space between Chinese text and Latin words or numbers
  where it improves reading (`token 上限`, `rules.toml`).
- Keep the brand **Tweakie** untranslated in every sentence and window title. `Claude Code`,
  `Anthropic API`, `OpenAI`, `Base URL`, `API 密钥`, `token`, `rules.toml` and shortcut names keep
  their product spelling.
- Prefer the wording a macOS or Windows user already knows, but do not copy OS-localized labels
  blindly; the sentence around the label must still read naturally.

## Glossary

| English | Chinese | Note |
|---|---|---|
| Ask Tweakie | 问问 Tweakie | Brand action; used by the tray, avatar and panel |
| General / Model / Access / Activity / Usage / Proactive / Shortcut / Advanced | 通用 / 模型 / 访问权限 / 活动 / 用量 / 主动 / 快捷键 / 高级 | Settings sections |
| agent | 智能体 | Not `代理`, which reads as an HTTP proxy here |
| proactive look | 主动查看 | One self-initiated look |
| look | 查看 | Short noun in limits and labels |
| ask | 提问 | A user-initiated question; also the trigger name |
| bubble | 气泡 | The cat's note window |
| recent activity | 最近活动 | Screens, window switches and clicks in memory |
| text ring | 文本环 | Bounded recent screen text |
| span | 片段；时长 | `片段` for a text span, `时长` for a time span |
| digest span | 摘要片段 | |
| settle / quiet | 静止 / 静默 | A window settles; a quiet window is a time gate |
| selection | 选区 | |
| context | 上下文 | |
| freshness | 新鲜度 | |
| hourly totals | 每小时统计 | The persisted usage buckets |
| hourly budget | 每小时预算 | |
| usage | 用量 | |
| endpoint | 端点 | |
| secure storage / OS credential store | 安全存储 / 系统凭据存储 | |
| allowlist | 允许列表 | |
| capture | 捕获 | Never translate as `截取`; screenshots are `截图` |
| never captured | 永不捕获 | Privacy list heading |
| question body | 问题正文 | Screen text an ask sends; the card is 提问时发送的内容 |
| screenshot policy | 截图策略 | Never send / When the text is thin / Always send |
| pace / how often it looks | 节奏 / 查看间隔 | A preset sets the same `look-every-secs` value |
| not running yet | 尚未运行 | Saved, but the look loop is not composed in this build |
| advanced rule groups | 高级规则组 | Technical `rules.toml` groups on the Advanced page |

## Platform notes

- Windows: the UI language comes from `GetUserDefaultUILanguage` (any Chinese LANGID selects the
  Chinese interface), enabled by the `Win32_Globalization` feature.
- macOS: the preferred-language list comes from `NSLocale`; the bundle ships
  `zh-Hans.lproj/InfoPlist.strings` with `CFBundleLocalizations` so the system permission dialogs
  can follow the language too. `scripts/bundle-app.sh` copies that folder before signing.
- The cat's own name, the tray icon and the window titles are UI, not a separate product brand:
  `Tweakie 设置`, `Tweakie 便签`, `Tweakie 高亮`, `Tweakie 伙伴`.

## Known limits

- `model-call` connection-test results and `rules` violation messages are produced below the UI
  boundary and remain English until they return structured codes instead of prose.
- The permission, agent, unit and applies labels on the Settings page are built in Rust from the
  catalog; keep their `tr` keys and English fallbacks together when editing `commands.rs`.
