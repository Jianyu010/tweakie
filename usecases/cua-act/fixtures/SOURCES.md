# Fixtures: cua-act

All synthetic (docs/specs/2026-10-23-use-cases.md §9).

| File | What | Source |
|---|---|---|
| `note.txt` | a short note with nothing in common with any other case | written for this suite |
| `windows-controls.ps1` | a WinForms window with a checkbox, radio, tab, tree, field and button, with fixed names | written for this suite |
| `windows-controls.toml` | the stable role, name, advertised actions and state of each control | written for this suite |
| `windows-scroll-to.ps1` | a WinForms details list with one offscreen row below the visible page | written for this suite |
| `windows-scroll-to.toml` | the role, name and advertised actions of the details list and button | written for this suite |
| `windows-scroll-controls.ps1` | a WinForms list with more items than fit | written for this suite |
| `windows-scroll-controls.toml` | the role, name and advertised actions of the list and button | written for this suite |
| `windows-menu.ps1` | a WPF button that opens a context menu in its own popup window | written for this suite |
| `windows-menu.toml` | the button and the menu item, the item optional while the menu is closed | written for this suite |
| `windows-type.ps1` | a WPF text field that advertises both the value and the input write | written for this suite |
| `windows-type.toml` | the field's role, name and advertised actions | written for this suite |
| `policy-granted.json` | a policy fixture that grants every semantic verb to the fixture app within budget | written for this suite |
| `policy-type.json` | the granted policy with the input verb added | written for this suite |
| `policy-batch.json` | the granted policy with up to five actions allowed per run | written for this suite |
| `policy-batch-budget.json` | the same grant with a two-action session budget and five per run | written for this suite |
| `policy-stopped.json` | the same grant with the e-stop set | written for this suite |
| `policy-empty.json` | the default-deny policy | written for this suite |
| `policy-background.json` | a background-mode grant for the fixture app's focus-independent verbs | written for this suite |
