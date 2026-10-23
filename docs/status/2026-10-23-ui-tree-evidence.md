- 2026-10-23 — **UI tree as context evidence (#105)**: `tweakie-tools` renders a driver's
  `UiNode` tree as one compact, untrusted `Evidence` text item with provenance and capture cost,
  capped at 20,000 characters; `tweakie-probe --ui-tree-evidence` prints it as the compiler would
  hand it over.
