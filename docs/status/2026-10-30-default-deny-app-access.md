- 2026-10-30 — **App access is default deny (#177)**: Settings lists running apps with stable-id
  switches; only allowed apps contribute pixels or text to direct asks and recent activity. macOS
  captures allowed windows only, policy revisions drop stale captures, changes clear the Recorder
  and open Session, provider sends are serialized with revocation, and history resumes only under
  an unchanged allowlist. Runnable use cases publish their `setup.allow` stable ids before capture.
