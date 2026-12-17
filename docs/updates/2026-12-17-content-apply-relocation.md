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
  recorded hash; otherwise it relocates by text. The body around the recorded offset is searched
  independently of the live caret or selection, so a moved caret, collapsed selection, moved
  paragraph or a caret moved into a header still finds a body slice; the live target (when it
  is in the body story, so another story's offsets are never mixed with body offsets) and a
  window up to 256 K units before the recorded offset (overlapping the forward window by the
  slice length) are always searched too, and the occurrence nearest the recorded offset wins
  over both directions. The story is judged where
  the slice was issued: a slice issued in a header story is still refused as not body text.
  Offsets are counted from the position each chunk reports, and a target that moves or whose
  bounds change mid-scan restarts the scan from the requested window start (or the target's new
  start when that moved right of it), so a clamped, moved or resized target cannot shift a match
  or mix chunks from two states; chunks are trimmed to the requested window end, and a window
  that ends inside a surrogate pair stops cleanly instead of re-reading at the last unit.
  Searches are bounded to 256 K units plus a chunk's allowance so a backward window's overlap
  tail is always read, and linear with overlapping matches; the internal search text is never
  sent to the model and is not refused by the private-key rule, while the conflict's current
  text is masked by the redactor and refused when the window starts inside an open private key
  (the scan's lookback shows the key before it, where masking cannot see the marker); the
  bounded read's private-key guard still runs on assembled read text, and an
  empty chunk over a non-empty span fails as no progress. A zero-length slice is refused again,
  since its hash
  covers only its offset. When the text is gone the apply returns
  `WordContentApply::TargetChanged { current }`, with the target's current text masked and
  bounded, which the write port reports as a conflict whose message carries that text. The
  editor's in-undo-record gate (document, span hash, IME) is unchanged.

  `ExcelContentReader` stores the cell hash a read showed next to each issued cell and validates
  a fresh cell read against that hash instead of the echoed version. Only a model-facing read
  refreshes issued refs and hashes: the validation read inside an apply, a pre-flight or a
  proposal diff does not touch them, so a sibling cell's stale ref stays refused until the model
  reads again. The harness re-reads for a proposal through a validation method on the content
  read port, which the live workspace maps to the non-remembering reads on both channels. A
  successful write records the read-back hash for a follow-up apply with the same ref.

  `OfficeContentReader::check` is a read-only pre-flight for both channels. `LiveWorkspace::write`
  runs it before `guard.check`, so an apply that cannot write neither shows an authorization
  card nor spends a grant. The foreground and idle gate (`write_ready`) guards Excel's typed
  entry only (`OfficeContentReader::needs_foreground`): a model-initiated typed write that
  cannot start returns `NeedsAuthorization` before Guard is asked, so no grant is spent and its
  card still comes up; the card's click rerun is exempt and brings Excel forward to type, and
  an allowed write re-checks the gate before applying. Word writes through a detached `Range`
  and starts without the foreground or an idle pause.

  Unit tests cover the relocated word apply (moved target bounds, text shifted earlier in the
  target, text appended after the slice, repeated text, UTF-16 offsets, insert after a relocated
  slice, a clamped scan start, a target that moves mid-scan, a shrinking target restarting from
  the requested start, a target whose bounds change mid-scan, a body scan restarting from its
  window start, a nearer earlier duplicate winning over
  a farther later one, a header selection not scanned as body offsets, a backward scan stopping
  at its window over a later private key, a shorter text shifted more than
  8 KiB earlier, collapsed and moved selections, a caret moved into a header, a header-issued
  slice refused, a certificate header split across a fetch chunk, an empty slice refused), the not-found conflict
  carrying the current text, the private key masked in that conflict, a conflict window
  starting inside a private key refused, a window ending inside a surrogate pair stopping
  cleanly, a backward scan covering the overlap tail of a long slice, the pre-flight check, the
  stale issued cell hash, the read-back update and a validation or proposal read leaving a
  sibling cell's hash alone, the proposal's validation port call, and the contract round trip
  without a version. The use-case notes for Word and Excel apply name the
  new refusal rules. Local gates: `cargo fmt --all --check`, `cargo clippy --workspace
  --all-targets --locked -- -D warnings`, `cargo test --workspace --locked`, the script tests,
  layers, i18n and use cases. Closes #601.
