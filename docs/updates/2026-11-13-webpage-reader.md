- 2026-11-13 — **Web page reader (#230)**: `protocols::WebPageReader` returns the URL locator
  first, then reads a public `http(s)` page with one anonymous `GET` or a local `file://` HTML
  document. The fetch has no cookies or browser profile, at most 5 redirects, an 8-second timeout
  and a 5 MiB body cap; the body is decoded by declared charset, `<meta charset>`, UTF-8, then
  Windows-1252. A small readability-style extractor prefers `article`/`main`/role=main, removes
  navigation, footers, scripts and styles, and emits clean text with 64 KiB inline, at most 20
  links (4 KiB reserved) and 2 KiB of viewport text; parsing is bounded by node, depth and
  attribute caps. An injected `LivePageProvider` consumes a #227 `PageSnapshot` and adds the
  tab's selection, scroll fraction and viewport text, labelled `app-live`/`live`/`same-source`;
  when it fails the issue is kept and the fetch still runs. HTTP 401/403/429 is a locator plus a
  `Downgraded` issue, other non-success statuses are `Failed`, non-HTML bodies are not extracted,
  and a login/captcha/anti-bot wall is a locator plus an issue with no content. Tweakie never uses
  the user's cookies, bypasses the wall or drives the user's browser. The reader checks
  cancellation and the caller's deadline, is `SideEffect::ReadsUserState`, and is registered in
  `probe-cli` without a live provider. Review hardening: the HTML-prologue and entity bounds are
  clamped to character boundaries (no panic on a page whose 1024th byte or entity window is
  mid-character), an unclosed script/style is dropped to EOF, redirects to loopback/private/
  link-local/single-label hosts are stopped, the blocking `send()` runs on a worker polled
  against `Cancel`, and a locator-only specific report no longer suppresses the generic
  accessibility fallback. Second review round: a void `<embed>` is skipped before the raw-tag
  rule so it cannot discard the rest of the page, password/CAPTCHA markers count only on a page
  with little text (a wall marker still counts anywhere), the live snapshot path applies the
  same wall and empty-content rules, a capped link list is flagged as truncated, the fallback's
  content check matches the `---` separator as a whole line, and a local file is opened
  non-blocking on Unix with the handle re-checked before an unbounded read. Third review round:
  attribute parsing always advances on a stray `/` (no hang on `<div a/b>`), `<br>`/`<hr>` keep
  the line break instead of joining the words around them, a local HTML file is trusted by its
  extension rather than re-sniffed by its first 1024 bytes, and the candidate weight is computed
  once per candidate. Fourth review round: class/id noise hints match whole tokens (a candidate
  article is never noise by a hint), the attribute budget is document-wide (8192 pairs), and a
  raw element closes only on a real end tag, so `</scriptx>` stays inside the script. Fifth review
  round: a literal `<` in prose stays text (and an unterminated tag marks the extraction
  truncated), a prefixed noise hint keeps its `-` separator (`share-` does not match `shared`),
  and a header charset that `encoding_rs` does not know no longer shadows a valid
  `<meta charset>`. Hermetic tests cover
  article extraction, login walls, refused and
  non-HTML responses, fetch failure, local files, live snapshots and caps, fallback, cancellation
  (including in-flight), redirect refusal, entity decoding, malformed HTML and the untrusted
  registry evidence. No live web evidence is claimed, and the capability manifest keeps its
  existing statuses. Refs #205 and #230.
