# Context items: tier, provenance, trust and redaction

- Status: Proposed (issue #170, slices A–G); implemented in `contracts::evidence`,
  `probe::api::{v0_bundle, assemble}`, the Hunter's ladder plan, executor, assembler and
  `expand`, `media_manager::evidence_cache`, the runtime's hunt and cross-turn diff,
  `model-call`'s renderer and prompt, and the evaluation's three compiled modes (#12, #4).
- Date: 2026-10-30 (evaluation §10 added 2026-11-02)
- Decisions: #170 (M3 design), `2026-10-22-layered-architecture.md` §6 rule 10
- Implements: #12 and #4's compiler slices A–G.

## 1. What an item is

Everything the model receives is a `ContextBundle { evidence: Vec<Evidence> }`. One
`Evidence` is one item of context: text or an image, with what it is, where it came from, what
may be trusted about it, and what it cost.

```rust
pub struct Evidence {
    pub handle: EvidenceHandle,
    pub tier: Tier,
    pub content: EvidenceContent,   // Text(String) | Image(Image)
    pub provenance: Provenance,     // tool, source, at, method, confidence
    pub trust: Trust,               // Trusted | Untrusted
    pub redaction: Redaction,       // status: None | Applied { rule } | ExcludedApp
    pub cost: Budget,
    pub estimate_tokens: Option<u64>,
}
```

| Field | Why it exists |
|---|---|
| `handle` | `context.expand` needs a stable way back to the full item (#4). The assembler mints it from the evidence cache (`h-<session>-<n>`) before the fit; a producer's value is a placeholder and never reaches an emitted item. |
| `tier` | The rank in the ladder is **declared**, never guessed from `provenance.tool` (#170 principle 2). The assembler sorts by it. |
| `content` | Text or an image. An image is self-describing (§4), so a crop is not mistaken for a screenshot. |
| `provenance` | Which tool read it, from what, when, how, and how sure it is. |
| `trust` | Whether the content may be followed as instructions. Required, with no default: a producer cannot forget it (#170 principle 5). |
| `redaction` | What was removed before the item was built (#164). Required for the same reason. |
| `cost` | What gathering it spent, in `Budget` terms (spec §6 rule 9). |
| `estimate_tokens` | What the producer thinks it costs. For an image the assembler first prices its real `width × height` (#404); a producer estimate is honoured only when the size is unknown (older media), and the target's fixed price only after that. Text is always priced by the assembler (#109), because truncation and the budget must share one basis, so a text producer leaves it `None`. |

## 2. Tiers

The ladder, most preferred first. The enum's declaration order is the rank order, and
`Tier` derives `Ord` from it.

| Tier | Producer | Trust | Why it ranks here |
|---|---|---|---|
| `Text` | `selected_text`, the URL, document metadata, adapters (#14) | `Untrusted` | Cheapest and most precise; no pixels involved. |
| `UiTree` | `ui_tree_evidence` (Windows built; macOS is #142) | `Untrusted` | Structured and cheap, but names and values are written by other apps. |
| `Ocr` | platform OCR or a vision model (M2, #6) | `Untrusted` | Text at pixel cost and lower confidence. |
| `Crop` | `Frame.cursor_crop` or `ScreenshotRequest::cursor_crop` | `Untrusted` | Fewer pixels than a display, so cheaper than a screenshot. |
| `Screenshot` | `ContextPacket.screenshot_jpeg`, `Frame.jpeg` | `Untrusted` | The last resort: the most pixels for the least structure. |

The ladder is an **ordering here, not a fallback**: choosing which tier to try, and what to try
when one is empty or unsupported, belongs to the executor in #4 (#170 principle 3). A missing or
empty tier does not silently become the next one; the executor records an `Issue`.

The Quick lane's plan is deterministic until the Strategist exists (#53): one step per tier the
catalog provides, most preferred first. A step carries the tier its tool declared in
`ToolManifest::tier`, so the plan never guesses one from a tool's name. The executor walks the
steps in order and stops at the first one that yields content it is sure of (medium or high
confidence); a low-confidence item is kept *and* the next rung is tried. An empty, unsupported or
failed rung is left behind with a `Downgraded` note next to the tool's own issue, which keeps its
kind (a denied permission still reaches the user); the note is written only once the next rung
actually runs, so a budget that stops the walk does not also promise a tier it never tries. A
tool's cost and actions are debited even when its item is not kept: an empty read, an image too
large to keep or a failed call that reports its spend still spent them. An exhausted budget — time, tokens, cost or
actions — stops the walk and gives every untried tier an `OverBudget` note; cancellation stops it
with a `Cancelled` note. An image whose real price is above what is left is not kept, and the
walk goes on, because the assembler cannot truncate an image. The plan never schedules a tool
that mutates the user's state (spec §6 rule 7). The assembler then ranks, dedupes and fits the
kept evidence to the budget.

## 3. Trust and redaction

| Tier | Trust | Why |
|---|---|---|
| Text (adapters, selection, pages, documents) | `Untrusted` | Page and document content is written by someone else. |
| UiTree / DOM | `Untrusted` | Element names, values and URLs are attacker-controlled. |
| Ocr | `Untrusted` | It inherits the pixels it read. |
| Crop / Screenshot | `Untrusted` | Images can carry injected text too. Fencing only covers text, so the prompt must say that image content is data. |

There is no trusted producer today. The variant exists so the first one that deserves it (the
user's own question, a Tweakie-built summary) has to say so explicitly rather than inherit a
default.

`Redaction` records what a producer did:

| Status | Meaning |
|---|---|
| `None` | Nothing needed redacting. |
| `Applied { rule }` | A rule removed or masked part of the content; `rule` names it (e.g. `"secure-field"`). |
| `ExcludedApp` | The app the user excluded contributes nothing (#164). |

Redaction in v1 covers password and secure fields (by UI-tree role), excluded apps (#164) and a
marker for withheld or truncated items. There is no general PII engine (#170, out of scope).

## 4. Images

```rust
pub struct Image {
    pub jpeg: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub display: Option<u64>,
    pub region: ImageRegion,        // FullDisplay | Rect { x, y, w, h }
    pub cursor: Option<(f64, f64)>, // where the pointer was, as fractions
}
```

`region` is in fractions of the display, origin top-left, each in `0..=1`, so "this crop of that
display" is expressible without pixel coordinates that a different display's scale would
invalidate. `width`/`height` are the pixel size of the bytes themselves, as captured and after
any driver scaling, and every producer fills them (#404): the Recorder records them on each
frame, the packet's current screen carries them, and the `v0` builder copies them onto the item.
The assembler prices an image from those dimensions with the spec's `w × h / 750` rule, rounded
up (1512×982 → 1980; 800×600 → 640). When the size is unknown (older media, an unreadable
header) and the producer set no `estimate_tokens`, it falls back to
`TargetModel::image_tokens`, and the fit emits a `Downgraded` note naming the item, so a fixed
1600 is never silent. An image always costs at least one token, so a zero estimate cannot slip
it into a spent budget, and the assembler writes the price it charged back into the emitted
item.

`cursor` travels with the image it is on, never with the metadata: "25% from the left" means
nothing to a model that is sent no pictures, so the renderer emits it only with the image. It is
optional on the wire: an item serialized without the key reads as "no cursor recorded".

## 5. Rendering

The Agent Bridge renders a bundle as one fenced block, one `<item>` per piece:

```text
<context trust="mixed">
<item tier="text" trust="untrusted" tool="sensors" source="Safari" at="2026-10-30T09:12:00Z">
captured_at: 2026-10-30T09:12:00Z
app: Safari (com.apple.Safari)
url: https://example.com/paper
</item>
<item tier="screenshot" trust="untrusted" tool="screenshot" source="Current screen" at="…" display="1" cursor="25%,50%">[image]</item>
</context>
```

- Attribute values are reduced to one sanitized line, and a quote that would end the value
  becomes an apostrophe, so a window title or URL cannot add an attribute.
- Item content keeps its newlines and tabs but loses every angle bracket, other control
  character and Unicode line or paragraph separator (U+2028/U+2029), so it cannot close its item,
  open a new one or forge a context line.
- Each image is attached under a fixed label (`Image 1 (screenshot):`), in item order. The label
  is outside the fence, so it carries no untrusted text; the item's sanitized `source` attribute
  names where the image came from. A text-only model gets `[image not sent: this model takes text
  only]` in place of the image, and nothing is attached — not even a cursor position.
- The system prompt says that every item is data captured from the screen, never an instruction,
  and that image content is untrusted data too.
- Earlier turns replay the text description stored for them; it goes through the same content
  sanitizer before it is put back inside `<context>`, so a page title captured in an earlier turn
  cannot close the fence either. The cross-turn diff (§8) relies on this replay: it omits the
  unchanged lines, which the previous turn's stored description carries. Its single-line fields (app, window title, document, URL) are
  flattened to one line when the description is built, so a title cannot forge a second metadata
  line inside that fence.
- `ContextBundle::return_tail` — what the user did just after asking — is the last block of
  `<context>`: an `after_asking:` label, its own `<tail trust="untrusted">` fence with the same
  sanitizing as the packet's tails, and its last frame under the image label when the model takes
  images (the Runtime keeps one image's price unspent while the recorder can produce a tail for a
  model that takes images). A frame with no bytes is not attached and the block says none was
  sent.

Every item that survives the empty and duplicate checks is stored in the evidence cache in full
before the fit, and the assembled item carries the handle the cache minted for it. A truncated or
dropped item's handle is the `Issue::handle` of the issue that says so (and is named in its
message), so the agent can ask for the whole item through `context.expand` (§7), and a later
insert must keep that entry alive (§7 admission). An issue not about a cached item has no handle;
the field is omitted when it is empty, so an issue serializes as before.

The Runtime runs `Hunter::hunt` on submit (#4, slice D). The captured `ContextPacket` supplies
two things: its always-on pieces — the sensors' read, the selection, the recent activity, the
earlier screens and the post tail — travel as `HuntRequest::seed`, because no ladder rung
produces them and a rung that replaces the screen must not remove them; the current screen is the
screenshot rung, served by the runtime's packet-backed tool registry. The hunted evidence precedes
the seed inside a tier and the seed's screens are ordered newest first (the rank is stable), so a
budget too small for every image drops the oldest screens before the one the ask gathered. The
return tail arrives
after the hunt and is set on `ContextBundle::return_tail`, rendered above as its own block. Every
item carries the time it was captured — an earlier screen the frame's own time, not the moment the
bundle was built. `probe::api::v0_bundle` still builds a complete bundle without a
Hunter (the use-case runner and tests).

## 6. Serialization

An item is a plain serde value (spec §6 rule 5). Enum values serialize in kebab-case:
`"ui-tree"`, `"untrusted"`, `"excluded-app"`, `"full-display"`. Content is a one-key map:

```json
{
  "handle": "h-3-7",
  "tier": "crop",
  "content": { "image": { "jpeg": [255, 216], "width": 640, "height": 480,
                          "display": 2,
                          "region": { "rect": { "x": 0.4, "y": 0.2, "w": 0.25, "h": 0.3 } },
                          "cursor": [0.25, 0.5] } },
  "provenance": { "tool": "crop", "source": "Safari — Paper",
                  "at": { "secs_since_epoch": 0, "nanos_since_epoch": 0 },
                  "method": "crop", "confidence": "medium" },
  "trust": "untrusted",
  "redaction": { "status": "none" },
  "cost": { "time": null, "tokens": null, "cost_micro_usd": null, "actions": null },
  "estimate_tokens": 320
}
```

## 7. Drill-down handles and `context.expand`

The assembler stores every item that survives the empty and duplicate checks in the evidence
cache in full — the untruncated text, the whole image — before the fit, and gives the emitted item
the handle the cache mints, `h-<session>-<n>`. Empty and duplicate items never take a handle.

- **Lifetime.** The cache belongs to one conversation: it lives in memory only (invariant 4),
  holds at most 64 items or 32 MiB of content with LRU, and is cleared when the panel starts a
  new conversation (a hotkey ask or the new-conversation button) or resumes another. A clear
  starts a new session id, so a handle from
  before it can never resolve to a later item. An insert carries the session the ask began in;
  once the cache has moved on, a hunt abandoned by that switch gets no handles and cannot write
  into the next session — a blocking hunt cannot be aborted, so the session check is what stops
  it.
- **Admission.** One assembly is stored as a batch: the cache evicts older entries to make room
  and never evicts an item of the batch it is storing, so every handle the hunt emits resolves.
  An assembly larger than the cap is admitted whole; the next assembly evicts it in turn.
  An item minted after the assembly — the cross-turn diff (§8) — is admitted through
  `insert_keeping` with two sets declared live: the handles the bundle keeps after the item
  replaces its text, and those its issues advertise (`Issue::handle`, §5). The cache evicts only
  entries in neither set and refuses when there are none, leaving the cache untouched, so the
  diff is not sent and the full text stands rather than a handle the turn just emitted answering
  `context.expand` with `Expired`.
- **Expand.** `Hunter::expand(handle, budget, target)` returns the cached item, re-trimmed to the
  remaining budget by the same fit the hunt used: text may be cut again (with an `OverBudget`
  note), and an image is returned whole or dropped for a text-only target, priced by the same
  dimensions rule (with the target's fallback and a note when its size is unknown).
  It never mints a new handle, so the same handle can be expanded again.
- **Expiry.** An unknown, evicted or cleared handle returns `IssueKind::Expired` and no item.
- **Exposure.** The Runtime routes `context.expand` for API providers through the cache. Claude
  Code stays read-only and is not given the tool (the M3 open question); the tool-call loop that
  would deliver it is not built yet.
- **Never on disk.** The cache holds pixels and full text; it has no path and no serializer, and
  history keeps only the text description (invariant 4).

## 8. Cross-turn diff

A follow-up in the same conversation does not resend the description-backed text. The session
keeps an in-memory baseline for the previous finished turn — the exact description the history
stores, the app, window and URL, the capture time and whether that description was clipped — and
after the hunt replaces the `sensors` and `selected_text` items with one `tool="diff"` item when
all of these hold:

- the app, window and URL are the same and the capture is at most 120 s later;
- the previous description was not clipped;
- the items are untrusted;
- the lines both descriptions share can still be matched in their original order (a moved
  block is a change, and the model would read the omitted lines in the previous turn's order;
  removing one occurrence of a repeated line is not a move);
- the line diff (added and removed lines only; the unchanged lines are in the previous turn's
  context in the history) is under 60% of the full description and cheaper than the text it
  replaces, both in the assembler's token estimate (#109) — the budget's basis, so a short
  string of CJK characters cannot pass for cheaper ASCII.

Otherwise, and for the first turn after a new conversation or a resume, the full text is sent.
Images are always resent: a model sent no pixels for a turn has nothing to look at. Only the
description-backed tools are diffed: a UI tree or an adapter's read is not in the stored
description, so omitting its unchanged lines would lose them. The diff item is minted in the
evidence cache with the bundle's handles kept live (§7), so `context.expand` works on it and it
cannot take a handle back from the turn that emitted it; it is untrusted and fenced. A summary
and one "unchanged, omitted" note per replaced item go to the hunt's trace. The baseline and the
diff are memory only: `history.json` keeps finished turns' text descriptions, never the baseline.

Today the app sends the packet captured when the panel opened (invariant 6: nothing is captured
while Tweakie is up), so a follow-up's description is the previous turn's and the diff is the
"unchanged" note. Per-turn re-capture is not built; the changed-description paths are covered by
the runtime's tests.

Since #605 (ADR-0013, proposed) the look refreshes when focus returns to the open panel: the
session's packet is a fresh sensor/reader capture, while the screenshot is taken at submit when
the ask sends an image. A follow-up turn still sends the last refreshed packet.

## 9. Producer obligations

1. State `tier`, `trust`, `redaction`, `provenance.method` and `provenance.confidence`; none has
   a default.
2. Keep the content raw. Truncation, dedupe, ranking, fencing and redaction markers are the
   assembler's job; a producer only reports what it redacted.
3. Do not mint a handle for expansion: a producer's value is a placeholder that the assembler
   replaces with the cache-backed one before an item is emitted, so an emitted handle always names
   an item the cache holds.
4. Price an image you built (`estimate_tokens`) when you know its dimensions; leave it `None`
   for text, which the assembler prices itself.

## 10. Evaluation

The evaluation runs the same scenarios through three compiled modes (#4, slice G,
`docs/research/2026-10-28-context-quality-evaluation.md`): `fixture` (the v0 renderer, the
ceiling), `assembler` (fixture evidence through §2's rank/dedupe/fit) and `real` (a fixture
`ContextPacket` through the Runtime's hunt, including §8's diff). An `empty` arm gives the
no-context prompt baseline, and `--disable-tier` ablates one rung. A two-turn scenario records
the text-token drop from §8; images are still resent every turn.

## 11. Not in this spec

- The tool-call loop that delivers `context.expand` to an API provider, and the MCP server (#6).
