- 2026-11-25 — **Three desktop papercuts (#379)**: Settings, its rail, and the pre-UI capture on
  a cat click.
  - **Minimized Settings is recalled.** Tray → Settings called `show()` and `set_focus()` on the
    existing window but left it minimized, so the window stayed collapsed. `open_settings_page`
    now un-minimizes first — only when `is_minimized()` is true, because `SW_RESTORE` would also
    return a maximized window to normal size — then shows and focuses.
  - **Advanced is in the rail's list.** A flex spacer pushed Advanced to the bottom while it is
    one of the same navigation pages; the spacer and its CSS are gone, so the rail reads General,
    Model, Access, Activity, Usage, Proactive, Shortcut, Advanced.
  - **A cat click no longer activates Tweakie.** The avatar, bubble and highlight windows were
    built focusable and patched afterwards with `WS_EX_NOACTIVATE`. tao rewrites `GWL_EXSTYLE`
    from its own flags on every window-flag change — including the `ignore_cursor_events` toggle
    that runs as the pointer nears the cat — which dropped the patched bit. The next click could
    then activate Tweakie, and the pre-UI capture saw Tweakie instead of the app the user was
    using (the hotkey path never touches that window, so it kept working). They are now built
    with `focusable(false)`, so tao's flag set keeps `WS_EX_NOACTIVATE` and macOS keeps
    `canBecomeKeyWindow` false across style updates; mouse clicks still reach the cat and bubble.
    No automated test drives OS activation; verified with `cargo fmt`, `cargo clippy -p ui
    --all-targets -- -D warnings`, `cargo test -p ui` (89 passed), the script gates and the UI
    strings gate. Refs #379.
