- 2026-11-24 — **A proactive bubble continues into a conversation (#340)**: expanding a
  proactive remark no longer pre-fills the composer with the bubble text as a user question. The
  remark becomes an assistant opening turn in the session and in saved history (an empty
  `question`, never a fabricated user line), and the user's next message continues that same
  conversation; the pre-UI capture taken while opening is carried as the turn's ambient
  observation (`context_description`, description only — screenshots never reach history) and the
  first question still sends the full capture. The `[proactive] enabled` switch remains the
  documented rollback: while it is off no proactive bubble can raise a conversation. The bubble
  the cat shows when an answer finishes is different: its Expand reopens the conversation the
  panel already holds (that answer's own), so it neither seeds a new conversation from the
  summary nor depends on the proactive switch. History's turn count counts only real questions,
  matching the title that skips the assistant opening turn. Design:
  [spec §4.5](../specs/2026-11-18-context-supply.md), step S8 in the
  [context-supply plan](../plans/2026-11-19-context-supply-steps.md).
