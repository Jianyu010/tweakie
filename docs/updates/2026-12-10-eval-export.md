- 2026-12-10 — **Evaluation exports write to a visible, configurable folder (#534)**.
  The Proactive page's "Offline evaluation" card is now "Evaluation data export": its title,
  note and buttons say the files are metadata for replay and summary tools outside Tweakie, and
  that exporting is not an evaluation result. The two actions write the same metadata as before
  (times, kinds, reasons and counts; never text, titles or URLs), but Rust now writes the file
  instead of the WebView's download flow, so the page can show the absolute path and an "Open
  containing folder" action.

  Exports go to a `Tweakie` folder inside the user's download folder by default, created on the
  first export; the page also shows the full folder and offers Change… and Restore default. A
  chosen folder is saved in `settings.json` (`exportDir`) and survives a restart; restoring the
  default clears the field. A chosen folder that is missing or unwritable makes the export fail
  with a visible error and leaves the saved setting alone — it is never created or replaced by a
  fallback. File names carry a local timestamp, and a same-second repeat gains a suffix, so two
  exports are always two files; a failed write removes its partial file.

  The folder is picked with the native dialog (`IFileDialog` with `FOS_PICKFOLDERS` on Windows,
  `NSOpenPanel` on macOS) and revealed through the OS (`ShellExecuteW` on Windows, `open` on
  macOS) from the last path this process wrote, so the page cannot point the action at an
  arbitrary file and no shell command line is built. The page reports a saved folder that
  disappeared before an export is attempted. A non-string `exportDir` in a hand-edited settings
  file reads as the default instead of resetting every other setting. Exported content, the
  recording surface, the look trigger and the Word loop are unchanged.

  Unit tests cover timestamped unique names, default-folder creation, a missing chosen folder
  staying untouched, a non-directory destination failing without overwriting its contents, the
  `exportDir` setting round-trip, and the camelCase `exportDir` view in the settings payload.
  `cargo test -p ui`, `cargo clippy -p ui --all-targets -D warnings`, the scripts tests, the
  layer check, the i18n check and the use-case check pass locally on Windows. The native picker
  and the live page were not exercised in this pass; macOS compilation and runtime evidence come
  from CI.
  - Closes [#534](https://github.com/Jianyu010/tweakie/issues/534).
