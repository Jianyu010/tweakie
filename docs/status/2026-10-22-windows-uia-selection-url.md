- 2026-10-22 — **Windows selection and browser URL (#74)**: the Windows driver reads the selected
  text through UI Automation (`TextPattern`/`TextPattern2`, no clipboard access) and the active
  browser URL through the address bar's `ValuePattern` for Chrome, Chromium, Edge, Brave, Vivaldi,
  Arc and Firefox (best effort). A dedicated MTA worker owns the COM client, with connection and
  transaction timeouts, `AutoSetFocus` off, panic isolation and Chromium cold-start retries. The
  address-bar ranking requires a locale-independent hint and a URL-shaped value, so page search
  boxes are rejected.
