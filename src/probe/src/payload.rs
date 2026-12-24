//! The `ContextPayload` assembler (spec §2, #322): every part of one look in the shape the
//! model will see. This is pure assembly — it reads no OS API and stores no pixels itself; the
//! caller passes the packet captured before any Tweakie UI appeared, the reader part it already
//! read (spec §3.0), and the image part it stored through the media port.
//!
//! The payload is assembled beside the old fields rather than replacing them: `ContextSummary`
//! is built from it, while the panel and the request keep reading the packet until S3-5b/S4.

use std::time::Duration;

use common::tokens::take_prefix;
use contracts::{
    AttentionClip, BodyAnchor, ContextBundle, ContextPacket, ContextPayload, Evidence,
    EvidenceContent, Freshness, ImageConsent, ImagePart, ImageReason, ImageRegion, Issue,
    MediaKind, ReaderPart, RecorderPart, SensorsPart, TextBudget,
};

use crate::ports::{CapturePolicy, MediaPort};
use crate::readers::reader_block;

/// The dialogue turn's body window (spec §2.6 `dialogue-body-tokens`).
pub const DIALOGUE_BODY_TOKENS: TextBudget = TextBudget::from_tokens(3_000);

/// The proactive look's body window (spec §2.6 `body-tokens`).
pub const LOOK_BODY_TOKENS: TextBudget = TextBudget::from_tokens(400);

/// How long the payload's image stays in the media store: long enough for one turn, never
/// written to disk.
pub const SCREENSHOT_TTL: Duration = Duration::from_secs(300);

/// Assemble the payload. `clip` supplies the recorder's event ring and text-span ring; `reader`
/// and `image` are what the caller already gathered: the reader part from [`reader_part`], the
/// image part from [`image_part`].
pub fn assemble_payload(
    packet: &ContextPacket,
    clip: &AttentionClip,
    reader: Option<ReaderPart>,
    image: Option<ImagePart>,
) -> ContextPayload {
    // The two tails have distinct owners (#406): the recorder carries the previous turn's post
    // tail, while the top-level field is this ask's return tail. A return tail cannot exist
    // before the user submits — the payload is assembled before the panel even shows — so the
    // session fills it once the tail settles (`Session::attach_tail`). The payload is
    // metadata-only (spec §2, §6), so the post tail keeps its events and drops its frames; the
    // packet's own copy stays untouched for the request's image policy.
    let mut post_tail = packet.post_tail.clone();
    if let Some(tail) = post_tail.as_mut() {
        tail.frames.clear();
    }
    ContextPayload {
        sensors: SensorsPart {
            captured_at: packet.captured_at,
            app_name: packet.app_name.clone(),
            app_id: packet.app_id.clone(),
            window_title: packet.window_title.clone(),
            document_path: packet.document_path.clone(),
            url: packet.url.clone(),
            // The selection's semantic limit is its token budget, not the driver's character
            // buffer: a CJK selection must not enter at four times the Latin cost.
            selected_text: packet.selected_text.as_deref().map(|text| {
                take_prefix(text, ContextPacket::MAX_SELECTED_TEXT.tokens())
                    .0
                    .to_owned()
            }),
            cursor: packet.cursor_in_screenshot,
            idle_ms: packet.idle_ms,
            capture_issues: packet.capture_issues.clone(),
        },
        recorder: RecorderPart {
            events: clip.events.clone(),
            spans: clip.spans.clone(),
            tail: post_tail,
        },
        reader,
        image,
        tail: None,
    }
}

/// Rebuild the payload's reader part from one reader `Evidence` item. The registry consumes the
/// `ReaderReport` into the rendered block before it returns, so the block is the structured
/// record that survives. Trimmed blocks omit neutral defaults (#589): a missing locator is
/// `none`/empty, missing `content.chars` is the body's own length, missing
/// `content.truncated` is false and a missing `content.anchor` is the head. `None` when the
/// item did not come from a reader or is not a reader block.
pub fn reader_part(evidence: &Evidence) -> Option<ReaderPart> {
    // The block format is plain text, so any captured text can imitate it: a page, a selection or
    // a document draft carrying the schema line must not become the reader part, and its length
    // must not pick the image's reason. Only the tool the item names may claim it.
    protocols::api::ReaderKind::from_tool_name(&evidence.provenance.tool)?;
    let EvidenceContent::Text(text) = &evidence.content else {
        return None;
    };
    let (metadata, body) = reader_block(text)?;
    let mut locator_kind = "none".to_owned();
    let mut locator_value = String::new();
    let mut position = Vec::new();
    let mut attention = Vec::new();
    let mut freshness = Freshness::Unknown;
    let mut total_chars = None;
    let mut truncated = false;
    let mut anchor = BodyAnchor::Head;
    for line in metadata.lines() {
        let Some((key, value)) = line.split_once(": ") else {
            continue;
        };
        match key {
            "locator.type" => locator_kind = value.to_owned(),
            "locator.value" => locator_value = value.to_owned(),
            "content.freshness" => freshness = parse_freshness(value),
            "content.chars" => total_chars = value.trim().parse().ok(),
            "content.truncated" => truncated = value.trim() == "true",
            "content.anchor" => anchor = parse_anchor(value).unwrap_or(BodyAnchor::Head),
            _ => {
                if let Some(name) = key.strip_prefix("position.") {
                    position.push((name.to_owned(), value.to_owned()));
                } else if let Some(name) = key.strip_prefix("attention.") {
                    attention.push((name.to_owned(), value.to_owned()));
                }
            }
        }
    }
    Some(ReaderPart {
        tool: evidence.provenance.tool.clone(),
        locator: (locator_kind, locator_value),
        position,
        attention,
        freshness,
        body: body.to_owned(),
        total_chars: total_chars.unwrap_or_else(|| body.chars().count()),
        truncated,
        anchor,
    })
}

/// The reader part the payload should carry: the first item that produced a body. A reader that
/// ran and found nothing does not make a part with an empty body; the ladder already has its
/// chance at submit, and an empty body would tell the status line "read 0 of 0".
pub fn first_body(evidence: &[Evidence]) -> Option<ReaderPart> {
    evidence
        .iter()
        .filter_map(reader_part)
        .find(|part| !part.body.trim().is_empty())
}

/// Store the captured screenshot behind a `MediaRef` and describe it as the payload's one image.
/// The bytes never enter the payload (ADR-0008); a store that refuses the put yields no image,
/// with its issues. `reason` is [`dialogue_image_reason`] once the body is known.
pub fn image_part(
    packet: &ContextPacket,
    media: &dyn MediaPort,
    capture: &CapturePolicy<'_>,
    reason: ImageReason,
    consent: ImageConsent,
    ttl: Duration,
) -> (Option<ImagePart>, Vec<Issue>) {
    let Some(bytes) = packet.screenshot_jpeg.as_deref() else {
        return (None, Vec::new());
    };
    let (media_ref, issues) = media.put_ephemeral(MediaKind::Screenshot, bytes, ttl, capture);
    if media_ref.id.is_empty() {
        return (None, issues);
    }
    let image = ImagePart {
        media: media_ref,
        width: packet.screenshot_width,
        height: packet.screenshot_height,
        display: packet.screenshot_display.unwrap_or(0),
        region: ImageRegion::FullDisplay,
        cursor: packet.cursor_in_screenshot,
        reason,
        consent,
    };
    (Some(image), issues)
}

/// Whether an ask may send its one current-screen image (spec §2.5). The ask carries no earlier
/// frames and no return-tail image, so this decision covers everything the user's consent reaches.
/// `Fallback` sends when the reader found no usable body or one below the floor; a sufficient
/// body for a `Text` app leaves the screen out. A `Visual` app sends regardless of body length.
/// The caller still combines this with the provider's image capability. `override_image` is the
/// one-shot per-question choice from the ask panel: `Some` replaces the consent policy for this
/// turn alone and is never written to rules.
pub fn ask_sends_image(
    consent: ImageConsent,
    body_tokens: Option<u64>,
    text_floor: TextBudget,
    visual_app: bool,
    override_image: Option<bool>,
) -> bool {
    if let Some(send) = override_image {
        return send;
    }
    match consent {
        ImageConsent::Never => false,
        ImageConsent::Always => true,
        ImageConsent::Fallback => {
            visual_app
                || !body_tokens
                    .is_some_and(|tokens| tokens > 0 && tokens >= text_floor.tokens() as u64)
        }
    }
}

/// Keep the ask's image budget to its one screen: the return tail never carries an image, and
/// when the policy says no image, no evidence image survives either. The caller removes the
/// seed's earlier frames before this runs; this is the final guard before the request is sent.
pub fn limit_ask_images(bundle: &mut ContextBundle, send_image: bool) {
    if let Some(tail) = bundle.return_tail.as_mut() {
        tail.frames.clear();
    }
    if !send_image {
        bundle
            .evidence
            .retain(|item| !matches!(item.content, EvidenceContent::Image(_)));
        return;
    }
    // The final guard also enforces the cap when an image is allowed: only the newest image
    // survives, which is the screen the user is on now. The caller normally removed the earlier
    // frames already; this keeps a second producer from raising cost or exposure.
    let keep = bundle
        .evidence
        .iter()
        .enumerate()
        .filter(|(_, item)| matches!(item.content, EvidenceContent::Image(_)))
        .max_by_key(|(index, item)| (item.provenance.at, *index))
        .map(|(index, _)| index);
    if let Some(keep) = keep {
        let mut kept = Vec::with_capacity(bundle.evidence.len());
        for (index, item) in std::mem::take(&mut bundle.evidence).into_iter().enumerate() {
            if index == keep || !matches!(item.content, EvidenceContent::Image(_)) {
                kept.push(item);
            }
        }
        bundle.evidence = kept;
    }
}

/// Why a dialogue turn carries its image. A `Visual` app (spec §9) is the strongest reason, since
/// its text read is the one the gate found insufficient, and a body below the floor is the
/// fallback case. A sufficient body for a `Text` app is the user's own dialogue turn rather than a
/// failed read; `ask_sends_image` decides whether that turn carries the image at all. An explicit
/// per-question include records `UserAsked`, since the user chose the image for this turn.
pub fn dialogue_image_reason(
    body_tokens: Option<u64>,
    text_floor: TextBudget,
    visual_app: bool,
    override_image: Option<bool>,
) -> ImageReason {
    if override_image == Some(true) {
        return ImageReason::UserAsked;
    }
    if visual_app {
        return ImageReason::VisualApp;
    }
    match body_tokens {
        Some(tokens) if tokens > 0 && tokens >= text_floor.tokens() as u64 => {
            ImageReason::UserAsked
        }
        _ => ImageReason::TextTooShort,
    }
}

fn parse_freshness(value: &str) -> Freshness {
    match value.trim() {
        "live" => Freshness::Live,
        "saved" => Freshness::Saved,
        "stale" => Freshness::Stale,
        _ => Freshness::Unknown,
    }
}

/// The inverse of `protocols`' `content.anchor` encoding (kept in step there).
fn parse_anchor(value: &str) -> Option<BodyAnchor> {
    let value = value.trim();
    if value == "selection" {
        return Some(BodyAnchor::Selection);
    }
    if value == "head" {
        return Some(BodyAnchor::Head);
    }
    if value == "tail" {
        return Some(BodyAnchor::Tail);
    }
    if let Some(rest) = value.strip_prefix("viewport:") {
        return rest
            .parse()
            .ok()
            .map(|scroll_pct| BodyAnchor::Viewport { scroll_pct });
    }
    if let Some(rest) = value.strip_prefix("page:") {
        return rest.parse().ok().map(|page| BodyAnchor::Page { page });
    }
    if let Some(rest) = value.strip_prefix("line:") {
        return rest.parse().ok().map(|line| BodyAnchor::Line { line });
    }
    value
        .strip_prefix("timecode:")
        .and_then(|rest| rest.parse().ok())
        .map(|anchor_s| BodyAnchor::Timecode { anchor_s })
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use contracts::{
        AttentionEvent, AttentionEventKind, AttentionTail, Budget, CaptureMethod, Confidence,
        EvidenceHandle, Frame, FrameTier, MediaLocation, MediaRef, Provenance, Redaction,
        RedactionStatus, TailKind, TargetKey, TextSpan, Tier, Trust, TtlPolicy,
    };
    use protocols::api::{Freshness as ProtocolFreshness, ReaderKind, ReaderLocator, ReaderReport};

    use super::*;

    fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(secs)
    }

    fn packet() -> ContextPacket {
        ContextPacket {
            captured_at: at(10),
            app_name: Some("Edge".into()),
            app_id: Some("msedge".into()),
            window_title: Some("Example".into()),
            document_path: Some("C:/notes.md".into()),
            url: Some("https://example.com/a".into()),
            selected_text: Some("the fold".into()),
            cursor_in_screenshot: Some((0.25, 0.5)),
            screenshot_jpeg: Some(vec![1, 2, 3]),
            screenshot_width: 1512,
            screenshot_height: 982,
            screenshot_display: Some(7),
            idle_ms: 1_500,
            capture_issues: vec!["accessibility off".into()],
            post_tail: Some(AttentionTail {
                kind: TailKind::Post,
                left_at: at(9),
                returned_to: None,
                frames: vec![Frame {
                    at: at(9),
                    display: 0,
                    tier: FrameTier::Tail,
                    jpeg: vec![4, 5, 6],
                    width: 1280,
                    height: 800,
                    cursor_crop: None,
                }],
                events: Vec::new(),
                issues: Vec::new(),
            }),
            ..Default::default()
        }
    }

    fn reader_evidence() -> Evidence {
        let mut report = ReaderReport::new(
            ReaderKind::WebPage,
            ReaderLocator::url("https://example.com/a"),
        )
        .position("viewport_scroll_pct", "0.4")
        .attention("selection", "the fold")
        .freshness(ProtocolFreshness::Stale)
        .content_window("first second third fourth", 16 * 1024);
        report.slice_body(
            BodyAnchor::Viewport { scroll_pct: 0.4 },
            TextBudget::from_tokens(10),
        );
        report.into_evidence(EvidenceHandle("reader-0".into()), Duration::from_millis(1))
    }

    #[test]
    fn every_part_is_filled_from_the_packet_and_clip() {
        let clip = AttentionClip {
            events: vec![AttentionEvent {
                at: at(9),
                kind: AttentionEventKind::FocusChanged {
                    display: None,
                    display_since: None,
                    app: Some("Edge".into()),
                    window_title: Some("Example".into()),
                },
            }],
            spans: vec![TextSpan {
                at: at(8),
                target: TargetKey {
                    app_id: Some("msedge".into()),
                    app_name: Some("Microsoft Edge".into()),
                    host: Some("example.com".into()),
                    document: None,
                },
                text: "the previous page".into(),
                total_chars: 17,
                anchor: BodyAnchor::Head,
                hash: 3,
            }],
            ..Default::default()
        };
        let payload = assemble_payload(&packet(), &clip, None, None);
        assert_eq!(payload.sensors.captured_at, at(10));
        assert_eq!(payload.sensors.app_name.as_deref(), Some("Edge"));
        assert_eq!(payload.sensors.app_id.as_deref(), Some("msedge"));
        assert_eq!(payload.sensors.window_title.as_deref(), Some("Example"));
        assert_eq!(
            payload.sensors.document_path.as_deref(),
            Some("C:/notes.md")
        );
        assert_eq!(
            payload.sensors.url.as_deref(),
            Some("https://example.com/a")
        );
        assert_eq!(payload.sensors.selected_text.as_deref(), Some("the fold"));
        assert_eq!(payload.sensors.cursor, Some((0.25, 0.5)));
        assert_eq!(payload.sensors.idle_ms, 1_500);
        assert_eq!(payload.sensors.capture_issues, ["accessibility off"]);
        assert_eq!(payload.recorder.events.len(), 1);
        assert_eq!(
            payload.recorder.spans, clip.spans,
            "the clip's text-ring bodies reach the payload"
        );
        let post_tail = payload
            .recorder
            .tail
            .as_ref()
            .expect("the recorder carries the previous turn's post tail");
        assert!(
            post_tail.frames.is_empty(),
            "the payload is metadata-only: the post tail keeps events, not pixels"
        );
        assert!(
            payload.tail.is_none(),
            "this ask's return tail does not exist before the user submits (#406)"
        );
        assert!(payload.reader.is_none());
        assert!(payload.image.is_none());
    }

    /// The payload's selection is clipped by its token budget, so a CJK selection cannot enter
    /// at four times the Latin cost and crowd the quick lane.
    #[test]
    fn the_payload_clips_a_selection_by_tokens() {
        let mut packet = packet();
        for (unit, kept) in [("中", 2_000usize), ("a", 8_000)] {
            packet.selected_text = Some(unit.repeat(kept + 1_000));
            let payload = assemble_payload(&packet, &AttentionClip::default(), None, None);
            let selected = payload.sensors.selected_text.expect("a selection");
            assert_eq!(selected.chars().count(), kept, "{unit}");
            assert_eq!(common::tokens::text_tokens(&selected), 2_000, "{unit}");
        }
    }

    #[test]
    fn a_reader_block_becomes_a_reader_part() {
        let part = reader_part(&reader_evidence()).expect("a reader block");
        assert_eq!(part.tool, "webpage_reader");
        assert_eq!(part.locator, ("url".into(), "https://example.com/a".into()));
        assert_eq!(
            part.position,
            [("viewport_scroll_pct".into(), "0.4".into())]
        );
        assert_eq!(part.attention, [("selection".into(), "the fold".into())]);
        assert_eq!(part.freshness, Freshness::Stale);
        assert_eq!(part.body, "first second third fourth");
        assert_eq!(part.total_chars, 25);
        assert!(!part.truncated);
        assert_eq!(part.anchor, BodyAnchor::Viewport { scroll_pct: 0.4 });
    }

    /// The structured report and the block parser must describe the same part: the text ring
    /// reads `ReaderReport::part()` while the payload reads the rendered block back.
    #[test]
    fn the_structured_part_matches_the_parsed_block() {
        let mut reports = vec![
            ReaderReport::new(
                ReaderKind::WebPage,
                ReaderLocator::url("https://example.com/a"),
            )
            .position("viewport_scroll_pct", "0.4")
            .attention("selection", "the fold")
            .freshness(ProtocolFreshness::Stale)
            .content_window("first second third fourth", 16 * 1024),
            ReaderReport::new(ReaderKind::Document, ReaderLocator::file("C:/notes.md"))
                .position("line", "2")
                .content_window("line two ".repeat(400), 16 * 1024),
            ReaderReport::new(ReaderKind::ScreenText, ReaderLocator::none())
                .origin(protocols::api::ContentOrigin::AppLive)
                .content_window("abcdef", 1_024)
                .content_from_end(true),
            ReaderReport::new(
                ReaderKind::Pdf,
                ReaderLocator::file("file:///tmp/paper.pdf"),
            )
            .content_window("page text", 4),
        ];
        for report in &mut reports {
            let anchor = report.preferred_anchor();
            report.slice_body(anchor, TextBudget::from_tokens(4));
        }
        for report in reports {
            let expected = report.part();
            let evidence = report.into_evidence(EvidenceHandle("reader-0".into()), Duration::ZERO);
            assert_eq!(reader_part(&evidence), Some(expected));
        }
    }

    #[test]
    fn a_trimmed_reader_block_parses_with_neutral_defaults() {
        let report = ReaderReport::new(ReaderKind::ScreenText, ReaderLocator::none())
            .origin(protocols::api::ContentOrigin::AppLive)
            .freshness(ProtocolFreshness::Live)
            .content_window("body", 1024);
        let evidence = report.into_evidence(EvidenceHandle("reader-0".into()), Duration::ZERO);
        let part = reader_part(&evidence).expect("a trimmed reader block");
        assert_eq!(part.locator, ("none".into(), String::new()));
        assert!(part.position.is_empty());
        assert!(part.attention.is_empty());
        assert_eq!(part.freshness, Freshness::Live);
        assert_eq!(part.body, "body");
        assert_eq!(part.total_chars, 4);
        assert!(!part.truncated);
        assert_eq!(part.anchor, BodyAnchor::Head);
    }

    #[test]
    fn a_truncated_trimmed_block_keeps_its_total_char_count() {
        let report = ReaderReport::new(ReaderKind::WebPage, ReaderLocator::url("https://x.test"))
            .freshness(ProtocolFreshness::Unknown)
            .content_window("abcdef", 4);
        let evidence = report.into_evidence(EvidenceHandle("reader-0".into()), Duration::ZERO);
        let part = reader_part(&evidence).expect("a truncated reader block");
        assert_eq!(part.locator, ("url".into(), "https://x.test".into()));
        assert_eq!(part.body, "abc…");
        assert_eq!(part.total_chars, 6);
        assert!(part.truncated);
        assert_eq!(part.anchor, BodyAnchor::Head);
    }

    fn text_evidence(text: &str) -> Evidence {
        Evidence {
            handle: EvidenceHandle("plain".into()),
            tier: Tier::Text,
            content: EvidenceContent::Text(text.into()),
            provenance: Provenance {
                tool: "plain_text".into(),
                source: None,
                at: at(1),
                method: CaptureMethod::Adapter,
                confidence: Confidence::High,
            },
            trust: Trust::Untrusted,
            redaction: Redaction {
                status: RedactionStatus::None,
            },
            cost: Budget::default(),
            estimate_tokens: None,
        }
    }

    fn image_evidence() -> Evidence {
        Evidence {
            handle: EvidenceHandle("h-image".into()),
            tier: Tier::Screenshot,
            content: EvidenceContent::Image(contracts::Image {
                jpeg: vec![1, 2, 3],
                width: 1512,
                height: 982,
                display: Some(7),
                region: ImageRegion::FullDisplay,
                cursor: None,
            }),
            provenance: Provenance {
                tool: "screenshot".into(),
                source: None,
                at: at(10),
                method: CaptureMethod::Screenshot,
                confidence: Confidence::High,
            },
            trust: Trust::Untrusted,
            redaction: Redaction {
                status: RedactionStatus::None,
            },
            cost: Budget::default(),
            estimate_tokens: None,
        }
    }

    fn tail_with_frame() -> AttentionTail {
        AttentionTail {
            kind: TailKind::Return,
            left_at: at(11),
            returned_to: None,
            frames: vec![contracts::Frame {
                at: at(11),
                display: 1,
                tier: contracts::FrameTier::Dense,
                jpeg: vec![9],
                width: 1512,
                height: 982,
                cursor_crop: None,
            }],
            events: Vec::new(),
            issues: Vec::new(),
        }
    }

    #[test]
    fn ask_image_policy_follows_consent_body_and_visual_class() {
        for (consent, body, floor, visual, sends) in [
            (ImageConsent::Never, None, 200, false, false),
            (ImageConsent::Never, Some(10), 200, true, false),
            (ImageConsent::Fallback, None, 200, false, true),
            (ImageConsent::Fallback, Some(0), 200, false, true),
            (ImageConsent::Fallback, Some(199), 200, false, true),
            (ImageConsent::Fallback, Some(200), 200, false, false),
            (ImageConsent::Fallback, Some(10), 200, true, true),
            (ImageConsent::Always, Some(2_000), 200, false, true),
            (ImageConsent::Fallback, Some(1), 0, false, false),
            (ImageConsent::Fallback, Some(0), 0, false, true),
        ] {
            assert_eq!(
                ask_sends_image(consent, body, TextBudget::from_tokens(floor), visual, None),
                sends,
                "consent {consent:?}, body {body:?}, floor {floor}, visual {visual}"
            );
        }
    }

    #[test]
    fn the_ask_override_replaces_the_consent_for_one_turn() {
        for (consent, body, visual) in [
            (ImageConsent::Never, None, false),
            (ImageConsent::Never, Some(2000), true),
            (ImageConsent::Fallback, Some(2000), false),
            (ImageConsent::Fallback, None, true),
            (ImageConsent::Always, None, false),
            (ImageConsent::Always, Some(2000), true),
        ] {
            let floor = TextBudget::from_tokens(200);
            assert!(
                ask_sends_image(consent, body, floor, visual, Some(true)),
                "explicit include sends for {consent:?}"
            );
            assert!(
                !ask_sends_image(consent, body, floor, visual, Some(false)),
                "explicit exclude drops for {consent:?}"
            );
            assert_eq!(
                dialogue_image_reason(body, floor, visual, Some(true)),
                ImageReason::UserAsked,
                "explicit include names the user as the reason"
            );
        }
    }

    /// The floor is measured in estimated tokens, so the same information clears it in either
    /// script: 200 CJK characters and 800 Latin characters are both at 200 tokens.
    #[test]
    fn the_floor_compares_estimated_tokens_across_scripts() {
        use common::tokens::text_tokens;

        let floor = TextBudget::from_tokens(200);
        for body in ["中".repeat(200), "a".repeat(800)] {
            let tokens = text_tokens(&body);
            assert_eq!(tokens, 200);
            assert!(
                !ask_sends_image(ImageConsent::Fallback, Some(tokens), floor, false, None),
                "a body at the floor is not thin"
            );
            assert_eq!(
                dialogue_image_reason(Some(tokens), floor, false, None),
                ImageReason::UserAsked
            );
        }
    }

    #[test]
    fn a_no_image_ask_drops_every_image_and_the_tail_frame() {
        let mut bundle = ContextBundle {
            evidence: vec![image_evidence(), text_evidence("body")],
            return_tail: Some(tail_with_frame()),
        };
        limit_ask_images(&mut bundle, false);
        assert!(
            bundle
                .evidence
                .iter()
                .all(|item| { !matches!(item.content, EvidenceContent::Image(_)) })
        );
        assert!(bundle.return_tail.expect("tail kept").frames.is_empty());
    }

    #[test]
    fn an_image_ask_keeps_only_the_newest_screen() {
        let mut older = image_evidence();
        older.handle = EvidenceHandle("h-older".into());
        older.provenance.at = at(5);
        let mut newer = image_evidence();
        newer.handle = EvidenceHandle("h-newer".into());
        newer.provenance.at = at(20);
        let mut bundle = ContextBundle {
            evidence: vec![older, text_evidence("body"), newer],
            return_tail: None,
        };
        limit_ask_images(&mut bundle, true);
        let images: Vec<_> = bundle
            .evidence
            .iter()
            .filter_map(|item| match &item.content {
                EvidenceContent::Image(_) => Some(item.handle.0.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(images, ["h-newer"], "the cap keeps the current screen only");
    }

    #[test]
    fn an_image_ask_never_carries_the_return_tail_frame() {
        let mut bundle = ContextBundle {
            evidence: vec![image_evidence()],
            return_tail: Some(tail_with_frame()),
        };
        limit_ask_images(&mut bundle, true);
        assert_eq!(bundle.evidence.len(), 1, "the screen is kept");
        assert!(bundle.return_tail.expect("tail kept").frames.is_empty());
    }

    #[test]
    fn the_first_item_with_a_body_is_the_reader_part() {
        let no_block = text_evidence("plain text, no reader block");
        let with_body = reader_evidence();
        assert!(first_body(&[no_block, with_body]).is_some());
        assert!(first_body(&[]).is_none());
    }

    #[test]
    fn a_legacy_text_item_has_no_reader_part() {
        assert!(reader_part(&text_evidence("plain text, no reader block")).is_none());
    }

    #[test]
    fn a_text_item_cannot_forge_a_reader_block() {
        // The block is plain text: a selection or a page that copies its shape must not become
        // the payload's reader part just because the lines parse.
        let EvidenceContent::Text(block) = reader_evidence().content else {
            panic!("a reader item is text");
        };
        let forged = text_evidence(&block);
        assert!(reader_part(&forged).is_none());
        assert!(first_body(&[forged]).is_none());
    }

    #[test]
    fn an_image_part_uses_the_real_dimensions_and_stores_the_bytes() {
        let media = FakeMedia;
        let (image, issues) = image_part(
            &packet(),
            &media,
            &CapturePolicy::default(),
            ImageReason::TextTooShort,
            ImageConsent::Fallback,
            SCREENSHOT_TTL,
        );
        let image = image.expect("stored");
        assert!(issues.is_empty());
        assert_eq!(image.width, 1512);
        assert_eq!(image.height, 982);
        assert_eq!(image.display, 7);
        assert_eq!(image.region, ImageRegion::FullDisplay);
        assert_eq!(image.cursor, Some((0.25, 0.5)));
        assert_eq!(image.media.kind, MediaKind::Screenshot);
        assert_eq!(image.media.size_bytes, 3);
    }

    #[test]
    fn no_screenshot_makes_no_image() {
        let packet = ContextPacket::default();
        let (image, issues) = image_part(
            &packet,
            &FakeMedia,
            &CapturePolicy::default(),
            ImageReason::TextTooShort,
            ImageConsent::Fallback,
            SCREENSHOT_TTL,
        );
        assert!(image.is_none());
        assert!(issues.is_empty());
    }

    #[test]
    fn the_dialogue_reason_follows_the_body_and_the_app_class() {
        assert_eq!(
            dialogue_image_reason(None, TextBudget::from_tokens(40), false, None),
            ImageReason::TextTooShort
        );
        assert_eq!(
            dialogue_image_reason(Some(0), TextBudget::from_tokens(40), false, None),
            ImageReason::TextTooShort
        );
        assert_eq!(
            dialogue_image_reason(Some(39), TextBudget::from_tokens(40), false, None),
            ImageReason::TextTooShort
        );
        assert_eq!(
            dialogue_image_reason(Some(40), TextBudget::from_tokens(40), false, None),
            ImageReason::UserAsked
        );
        assert_eq!(
            dialogue_image_reason(Some(400), TextBudget::from_tokens(40), true, None),
            ImageReason::VisualApp,
            "a measured `Visual` app keeps the image reason whatever the body"
        );
    }

    #[test]
    fn anchors_round_trip_through_the_block_encoding() {
        for anchor in [
            BodyAnchor::Selection,
            BodyAnchor::Viewport { scroll_pct: 0.4 },
            BodyAnchor::Page { page: 3 },
            BodyAnchor::Line { line: 42 },
            BodyAnchor::Timecode { anchor_s: 12.5 },
            BodyAnchor::Tail,
            BodyAnchor::Head,
        ] {
            let encoded = protocols::api::anchor_label(anchor);
            assert_eq!(parse_anchor(&encoded), Some(anchor), "{encoded}");
        }
    }

    /// A store that accepts every put and reports the bytes it was given.
    struct FakeMedia;

    impl MediaPort for FakeMedia {
        fn put_ephemeral(
            &self,
            kind: MediaKind,
            bytes: &[u8],
            ttl: Duration,
            _: &CapturePolicy<'_>,
        ) -> (MediaRef, Vec<Issue>) {
            (
                MediaRef {
                    id: "media-1".into(),
                    kind,
                    location: MediaLocation::Memory,
                    ttl: Some(TtlPolicy {
                        created_at: SystemTime::now(),
                        duration: ttl,
                    }),
                    size_bytes: u64::try_from(bytes.len()).unwrap_or(u64::MAX),
                    created_at: SystemTime::now(),
                    issues: Vec::new(),
                },
                Vec::new(),
            )
        }
    }
}
