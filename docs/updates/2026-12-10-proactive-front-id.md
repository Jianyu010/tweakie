- 2026-12-10 — **A due proactive look authorizes the live front by its stable id (#536)**.
  The call-time re-check compared the ring's app against the allowlist; the ring records a
  display name, while the allowlist is keyed by the stable executable id, so any app whose
  display name differs from its executable (for example `Microsoft Edge` against `msedge.exe`)
  was refused as `front changed` after the first window switch and no look reached the judge.
  `front_is` now only answers whether the live front is still the ring's app; the allowlist is
  checked against the live front's stable id. A tray draft keeps that authorized id for its
  later re-check instead of the display name, so a draft written for such an app is no longer
  discarded when opened. The packet's workspace identity keeps the display name for the model.
  Unit tests cover a display-name ring app against a path-keyed allowlist, a different live
  front, a revoked front, a name-only fallback and a draft re-check through its stable id.
  - Closes [#536](https://github.com/Jianyu010/tweakie/issues/536).
