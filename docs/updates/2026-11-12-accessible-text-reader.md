- 2026-11-12 — **Generic accessible-text reader for unadapted apps (#240)**: readers now have a
  sixth kind, `screen-text` (`screen_text_reader`), for apps without a dedicated adapter. It
  reads the focused window's UIA/AX tree bounded by depth and node count and renders it through
  the shared `ui_tree` text renderer, producing one `ReaderReport` with `locator.type=none`,
  `position.window`, `content.origin=app-live`, `content.freshness=live` and
  `content.position_alignment=same-source`. A walk cut by the depth, node or time bound sets
  `content.truncated` and lowers confidence, an empty tree is a `Downgraded` note instead of an
  empty live block, and a secure text field's value is never read. It is a
  fallback reader: `ReaderRegistry::capture` runs specific readers first and offers it only when
  none produced evidence, recording one `Downgraded` note per skipped fallback otherwise. The
  read carries the context app's pid and both drivers refuse a different foreground process
  instead of returning another app's tree in between. The capability manifest gains three `any`
  opener rows (Windows UIA and macOS AX as `expected`, Linux as `unsupported`), taking the seed
  to 46 openers; a deliberate unsupported row stays visible on the platform it refuses instead
  of being filtered out of the capability view. The macOS driver now implements
  `ui_tree` over AX under the Accessibility permission and the default-deny capture policy; the
  walk sets a short messaging timeout per element, stops after an overall budget like the
  Windows walk, and never changes focus or user state. Windows
  evidence is local; macOS is compile-checked and awaits CI evidence; Linux stays compile/test
  only. Refs #205, refs #240.
