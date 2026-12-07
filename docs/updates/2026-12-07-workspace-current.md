- 2026-12-07 — **`workspace.current` answers with document metadata only (#494)**.
  `contracts` gains `WorkspaceInfo` and `WorkspaceSelection` and the `document` content kind: the
  bound workspace's id, the document id and a display label only when it differs from the id,
  whether it has unsaved changes (`dirty`, absent when the app cannot report it), a conservative
  `secure` flag, the selection's start and end, the caret's position (reported at the selection
  end where the channel sees only a normalized range), the actions the workspace declares and
  the channel the read used. A workspace declares `read` always, and `replace`/`insert` only when the document is
  writable and the selection sits in the body text; an unknown protection state is reported as
  secure, so an unreadable write capability is never offered.

  The Word adapter reads no text: it attaches with `GetActiveObject` only (a closed Word is
  never started), reads `Documents.Count`, `ActiveDocument`, the document identity,
  `Saved`, `ProtectionType`, `ReadOnly` and the active window's selection story and range
  bounds through the same bounded STA worker as the existing live selection read. It never
  calls `Text`, `Select`, `Activate` or any write, so the metadata read neither renders body
  text nor moves the selection or focus. A non-Word capture costs no COM read.

  Four outcomes stay distinguishable at the tool boundary: an open document (with `dirty`
  reporting saved or unsaved), no open document, a capture that is not a document workspace,
  and an app that could not be read. The middle two are `Unsupported` notes and the last is a
  `Failed` issue — never fabricated metadata. The model receives one untrusted text evidence
  block whose fields are one-lined and bounded, so a document label cannot forge a second line
  or close the fenced block.

  The UI ask path implements the port from the packet captured before the panel appeared, so
  `workspace.current` describes the app the conversation was captured over rather than whatever
  is focused when the model asks. `content.read` and `content.edit` keep their `Unsupported`
  answers until their adapters land.

  `probe-cli workspace-gate [--runs N]` measures the metadata read's p50/p95 against the running
  Word document and checks the non-Word answer once; it prints document digests, states and
  timings only, never the path, name, selection text or body. Acceptance is pinned by unit
  tests for the metadata answer, field sanitization, all four states and the unreadable-app
  error, plus the local format, lint, workspace test, layer, i18n and use-case gates.
  - Refs [#494](https://github.com/Jianyu010/tweakie/issues/494), part of #205.
