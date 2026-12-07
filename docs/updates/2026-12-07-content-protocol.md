- 2026-12-07 — **The content protocol is frozen and the model sees six tools (#492)**. `contracts`
  gains the shared content values every workspace adapter must return: a `ContentNode` with an
  opaque `ContentRef`, a kind, bounded text, a typed value, the actions it declares, the channel
  actually used and optional children; a `TargetVersion` of
  `{workspace_id, document_id, target_anchor, target_hash}`; and a `ContentEditRequest` whose
  apply carries either `expected_version` or a non-blank `proposal_id`. The ref is never parsed by
  shared code or built by the model — a read returns it and an edit echoes it back. The version
  tuple is the whole validity rule: an edit at the target anchor or hash invalidates the ref, an
  edit elsewhere in the document does not, and the document revision is carried only for display
  and diagnosis. A blank part is malformed rather than a match — for a version built anywhere,
  not only for one that arrived as JSON — a malformed or unknown-field version is refused
  instead of coerced, a `null` optional argument reads as absent rather than as a parse failure,
  a node declares its actions and an undeclared one is refused, and an apply that names neither a
  read nor a proposal is refused before any adapter runs. `Unsupported` and `Unknown` stay ordinary outcomes: an unwired content tool answers with
  a note, never with fabricated content.

  The model-visible catalog is now exactly six names, declared in one place
  (`ToolName::ALL`): `workspace.current`, `content.read`, `content.edit`, `desktop.snapshot`,
  `desktop.read` and `desktop.act`. The bare `act` name is renamed rather than aliased, and
  `context.expand` and `context.hunt` are no longer offered; there is no second spelling for a
  tool. The provider declaration, argument parse, echo, policy check and ask path all read the
  same catalog, and the three content names ship with their specifications and `Unsupported`
  handlers until their adapters land in the following changes.

  Acceptance is pinned by tests rather than by a live run: a catalog test asserts the exact six
  names and that the retired ones do not parse, the content-module tests cover version matching,
  malformed input, undeclared actions and the missing-version refusal, and the agent-loop tests
  use the catalog's desktop tools for their rounds. The use-case tree gate validates the new
  documented regression case for a question that used to drill down through `context.expand`;
  the runner cannot drive a tool round yet, so that case stays documented until it can.
  - Refs [#492](https://github.com/Jianyu010/tweakie/issues/492), part of #205.
