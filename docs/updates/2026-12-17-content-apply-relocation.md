- 2026-12-17 — **Content apply locates the read slice by text, needs no echoed version, and
  refuses before Guard when it cannot write (#601)**. A Word request to replace selected text was
  answered with a conflict, then a foreground refusal, then a spent authorization budget, and
  the document was never changed though nothing had touched it in between. The apply path
  refused on a strict version echo, a foreground and idle gate Word's COM write does not need,
  and exact target bounds; each doomed attempt also popped the authorization card and spent one
  of the conversation's three grants.

  `content.edit` apply no longer needs `expected_version`: the field is accepted for
  compatibility and ignored, and the proposed-version refusal (`EditRequestRefusal`) is gone.
  The tool description, guidance and schema now say to pass the read's ref unchanged with the op
  and value, and to apply a proposal with the proposal's own fields.

  `WordContentReader` keeps the read it handed out for each ref — slice text, raw hash and
  whether the target continued — in its issued table. An apply re-reads the target from the
  recorded offset: when the same slice text still starts there it takes the fast path with the
  recorded hash; otherwise it searches the live target's text for that slice (bounded to 256 K
  units, in linear time with overlapping matches), picks the single occurrence, or the one
  nearest the recorded offset, and hashes the slice at the located position. The scan applies
  the bounded read's private-key guard to every chunk it reads and refuses a target that
  begins or ends inside a key instead of echoing it, and an empty chunk over a non-empty span
  fails as no progress. When the text is gone the apply returns
  `WordContentApply::TargetChanged { current }`, with the target's current text masked and
  bounded, which the write port reports as a conflict whose message carries that text. The
  editor's in-undo-record gate (document, span hash, IME) is unchanged.

  `ExcelContentReader` stores the cell hash a read showed next to each issued cell and validates
  a fresh cell read against that hash instead of the echoed version. Only a model-facing read
  refreshes issued hashes: the validation read inside an apply or proposal does not touch them,
  so a sibling cell's stale ref stays refused until the model reads again. A successful write
  records the read-back hash for a follow-up apply with the same ref.

  `OfficeContentReader::check` is a read-only pre-flight for both channels. `LiveWorkspace::write`
  runs it before `guard.check`, so an apply that cannot write neither shows an authorization
  card nor spends a grant. The foreground and idle gate (`write_ready`) also runs before
  `guard.check` and now guards Excel's typed entry only
  (`OfficeContentReader::needs_foreground`); Word writes through a detached `Range` and starts
  without the foreground or an idle pause.

  Unit tests cover the relocated word apply (moved target bounds, text shifted earlier in the
  target, text appended after the slice, repeated text, UTF-16 offsets, insert after a relocated
  slice), the not-found conflict carrying the current text, the private-key refusal in the
  scan, the pre-flight check, the stale issued cell hash, the read-back update and a validation
  read leaving a sibling cell's hash alone, and the contract round trip without a version. The use-case notes for Word and Excel apply name the
  new refusal rules. Local gates: `cargo fmt --all --check`, `cargo clippy --workspace
  --all-targets --locked -- -D warnings`, `cargo test --workspace --locked`, the script tests,
  layers, i18n and use cases. Closes #601.
