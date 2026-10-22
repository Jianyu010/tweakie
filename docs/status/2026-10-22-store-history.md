- 2026-10-22 — **Conversation history lives in `tweakie-store` (#53)**: `Conversation`,
  `ConversationTurn` and `ConversationStore` moved unchanged from `tweakie-agent` to the new L1
  crate `tweakie-store` (`history`, behind its `api` facade); `history.json` keeps its path and
  format.
