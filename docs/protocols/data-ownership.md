# Authoritative data ownership

[Documentation updates](../UPDATES.md) · [Pending entries](../updates/README.md)

**Status: accepted ownership boundaries (`media-manager`, `guard`, `driver`, `recorder`, `ambient-rt`, `ui`); SQLite WAL schema evolution accepted under RFC #198 (ADR-0007).**

Every data domain in Tweakie has exactly one authoritative owner. No cross-owner
direct database writes, shared mutable caches, or back-door filesystem mutations are
permitted. External readers access data strictly through the owning crate's public `api`.

---

## 1. Data ownership matrix

| Owner | Authoritative state | Write boundary & persistence |
|---|---|---|
| `media-manager` (L1) | **Conversation history:** `ConversationStore` turns (question, answer, text-only context description, timestamp), FTS5-searchable and erasable by time or conversation. Bound to the allowlist revision at creation.<br>**Metadata log:** Accepted `MetadataRecord`s, FTS5-searchable, erasable by time, session, or app.<br>**Evidence cache:** In-memory full context items behind drill-down handles (`h-<session>-<n>`), LRU 64 items / 32 MiB.<br>**Blob store:** Content-addressed disk artifacts (`Artifact`, `MediaRef`, `LeaseId`/TTL).<br>**Usage hours:** One row per `(hour, mode)` with call, token, cached-token, image, spoke, silent, error and over-budget counts only — never a question, title, URL, document or body ([ADR-0009](../adr/0009-usage-ledger.md)). | Writes through `media_manager::api::{ConversationStore, MediaManager, UsageStore}` into separate SQLite WAL stores (`history.sqlite3`, `base/media.sqlite3`, `usage.sqlite3`, [ADR-0007](../adr/0007-media-manager-sqlite-store.md), [ADR-0009](../adr/0009-usage-ledger.md)); stores open lazily, so ephemeral-only use creates no file. `UsageStore` keeps only the hourly aggregate; per-call details live in `ambient-rt`'s memory and are lost on restart, and `clear()` deletes the rows then vacuums so no counts linger. Artifact bytes live in the content-addressed object store `base/media/objects/<2 hex>/<sha256>`, recorded by logical name in the `media.sqlite3` artifact index (schema v2); `gc` reconciles the two and imports legacy `base/media/<name>` files once by streaming (hash, copy, verify), never buffering them whole. Erasure deletes then checkpoints and VACUUMs. Artifacts are not app-scoped: the content-addressed store records no app association, so `MediaErase::App` removes metadata records only and already-saved artifact objects remain; a future app-scoped erasure surface must state that limitation to the user before it runs (owner decision, 2026-11-13, #253). Both stores also run `PRAGMA wal_checkpoint(PASSIVE)` after a successful write once the `-wal` sidecar has grown 4 MiB since the last check (growth, not absolute size, because a passive checkpoint leaves the file at its high-water mark), and expose `checkpoint()` for a periodic caller tick; an incomplete checkpoint (a reader's snapshot) is reported and retried, and it never replaces the erasure's `TRUNCATE` + `VACUUM` (#252). `EvidenceCache` and ephemeral media are strictly in-memory (RAM only). Large ephemeral frames (at least 256 KiB) reuse a bounded pool of released buffers (16 buffers or 16 MiB by default); a buffer is zeroed across its whole capacity before retention and only large puts draw from it, a reused buffer is at most twice the frame's size so uncounted checked-out capacity cannot hide memory outside the item budget, and a refusal stores nothing; no stale pixels or earlier-session bytes survive, and an ephemeral-only workload still creates no file (#251). An ephemeral put is refused over budget by default; `put_ephemeral_with` can opt into eviction that reclaims, in priority order, expired items, frames of inactive displays, other unleased frames, then the oldest item, never a live-leased or pinned item or a display's newest unexpired frame unless the newcomer belongs to that display, and a refused put evicts nothing. A `MediaLocation::Memory` ref is producer-relative: the bytes live in the process that stored them. Another process fetches them over the Probe IPC ([ADR-0008](../adr/0008-loopback-media-fetch.md)) under a per-launch bearer token, in bounded base64 chunks whose lease the Probe holds until EOF or disconnect, and re-homes the copy explicitly in memory through `ambient-rt`'s `api::fetch_into` — never on disk, and never treating the producer's id as a local one. Production puts reach the store through the `ambient-rt` port adapter (#243): it performs the memory-only `gc_ephemeral` sweep, calls the evicting `put_ephemeral_with` with the producer's display/priority, reports each reclaimed id as an `OverBudget` note and answers a refusal with an empty-id `MediaRef`; it never opens the artifact database or sweeps `base/media`. The desktop app and the Probe daemon each construct their own manager. Every media write entry point requires the caller's `CapturePolicy`: `put_ephemeral`, `put_ephemeral_with` and `put_artifact` refuse with `PermissionDenied` before any budget check, sweep, database open, directory creation or object write while capture is paused or the frontmost app is denied, and an unidentified frontmost app is denied whenever a deny list exists (#250). The Probe derives the policy from the request's deny list and the focus event in force when each frame was captured; `fetch_into` applies it before contacting the Probe, so a refused capture neither reads nor re-homes pixels. |
| `guard` (L1) | **Capture policy allowlist:** Set of allowed stable app IDs, with monotonic revision epoch.<br>**Capability grants & action budgets:** Active grants and remaining token/action limits.<br>**Confirmation tickets & audit log:** Outstanding `ConfirmTicket` records and append-only action audit journal. | Writes through `guard::api::Guard`. Policy and grants in OS app support data directory; audit log is append-only. |
| `driver` (`-macos`, `-windows`, L1) | **OS secret credentials:** API keys (`anthropic-api-key`, `openai-api-key`, `claude-code-api-key`) and system proxy configurations. | Writes through `driver::api::OsDriver::secret_{set,delete}` into macOS Keychain or Windows Credential Manager. |
| `recorder` (L2) | **Attention video buffer:** Dense tier (10 s, display under cursor at 2 fps, other displays at 0.5 fps), sparse tier (3 min focus/click/scroll milestones, max 60 frames / 15 MB), and 10-minute interaction event track. | Writes in `recorder::api::Recorder` memory ring buffers. **Never written to disk.** Cleared when recording pauses, on allowlist change, or on exit. |
| `ambient-rt` (L4) | **Active session state:** `Session` model, uncommitted turn drafts, attention clip `Arc`, and cross-turn diff baselines.<br>**Routing & arbitration:** `ThemeRouter` session tracking, `WorkerRouter` concurrency limits, and `PresentationArbiter` grade levels.<br>**Usage aggregation:** `Ledger` hourly buckets and the memory-only recent-call ring. | Maintained in `ambient_rt::api::Session` memory state machine. Diff baselines and theme sessions are never written to disk. `Ledger` charges `AgentOutput::Usage` into `media-manager`'s `UsageStore`; at most 200 per-call records stay in memory, and at most 30 days of hourly buckets are kept (ADR-0009). |
| `ui` (L5) | **User settings & UI state:** `settings.json` (agent choice, endpoint base URLs, model IDs, image toggle, hotkey preset, allowlist display items), and Tauri window coordinates. | Writes to `settings.json` in user data directory via Tauri filesystem APIs. |

---

## 2. Invariants and lifecycle rules

### Ephemeral pixel memory guarantees
Under Invariant 4, screenshots and raw video frames are strictly ephemeral:
- `ConversationStore` strips clips, previous frames, and tails before serializing turns
  to disk (`describe_for_history()`). History retains only textual descriptions.
- `EvidenceCache` items live in memory only. When the user switches sessions, resets the
  conversation, or modifies app access permissions, the cache is completely purged and a
  new session ID is minted.
- Stale drill-down handles (`h-<old_session>-<n>`) immediately fail with `Issue::expired()`.

### Allowlist binding and revocation propagation (#177)
- Every conversation turn is permanently bound to the stable allowlist configuration under
  which it was captured.
- If the user modifies the allowlist in Settings, the revision epoch increments. In-flight
  captures matching the old epoch are discarded.
- The `Recorder` drops its current buffer, the `EvidenceCache` is cleared, and active
  conversations under the old policy can be read in history read-only, but cannot be resumed
  without re-verifying context under the new policy.

### Data storage directories
All persistent files must be stored within the operating system's designated user data
directory:
- **macOS:** `~/Library/Application Support/app.tweakie/`
- **Windows:** `%APPDATA%\app.tweakie\`
- **Linux / CI:** `$XDG_DATA_HOME/tweakie/` (or `~/.local/share/tweakie/`)

Within those roots, the desktop app keeps history and its `MediaManager` under `<Tauri data
dir>/Tweakie`, while the Probe daemon reserves `<app data>/app.tweakie/probe`
(`/tweakie/probe` on Linux) for its own manager; that store is ephemeral-only and creates no
file.

No database file, history JSON, temporary capture blob, or log file may ever be created
inside the repository source tree (`src/` or `docs/`).
