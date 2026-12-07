use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::Budget;

/// One piece of context, with what it is, where it came from and whether it may be trusted
/// (spec §6 rule 10, #12). Every field is required: a producer states the tier, the trust and the
/// redaction status rather than letting a default hide a missing decision.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Evidence {
    pub handle: EvidenceHandle,
    /// Which rung of the ladder this item is (#4). Declared by the producer, never guessed from
    /// `provenance.tool`: the assembler ranks by it.
    pub tier: Tier,
    pub content: EvidenceContent,
    pub provenance: Provenance,
    /// Whether the content may be trusted. Page, document and image content is `Untrusted`: it
    /// reaches the agent fenced as data, never as instructions.
    pub trust: Trust,
    /// What the producer did to redact it, and why.
    pub redaction: Redaction,
    /// What gathering it spent.
    pub cost: Budget,
    /// What the producer estimates the content costs in tokens. For an image the assembler
    /// first prices its own [`Image::width`] × [`Image::height`] by the spec's `w × h / 750`
    /// rule (#404); this estimate is honoured only when those are unknown (older media), and
    /// [`TargetModel::image_tokens`](crate::TargetModel::image_tokens) only after that, with a
    /// `Downgraded` note. Every image costs at least one token, and the assembler writes the
    /// price it charged back into the emitted item. Text is always priced by the assembler's
    /// own estimate (#109), which must match the one truncation uses, so a text producer leaves
    /// this `None` and the assembler clears it.
    pub estimate_tokens: Option<u64>,
}

/// Opaque id the evidence cache mints for an item, passed back to resolve it whole.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct EvidenceHandle(pub String);

/// The tier ladder, most preferred first (#4). The variant order is the rank order: text is
/// cheapest and most precise, a full screenshot is the last resort.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Tier {
    /// Extracted text: selected text, a URL, document metadata, an adapter's read.
    Text,
    /// The accessibility tree or DOM of the foreground window.
    UiTree,
    /// Text read from pixels by OCR.
    Ocr,
    /// A crop of the display around the point of interest.
    Crop,
    /// A whole display.
    Screenshot,
}

/// Whether an item may be trusted as instructions. No item is: everything captured from the
/// user's screen can be written by a third party. The variant exists so a future producer (the
/// question itself, a Tweakie-built summary) can say so explicitly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Trust {
    Trusted,
    Untrusted,
}

/// How the content was captured, so a consumer can judge it without parsing `provenance.tool`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CaptureMethod {
    /// Read from the OS's sensors (focused app, cursor, selection).
    Sensor,
    /// The accessibility tree or DOM.
    UiTree,
    /// Read from pixels by OCR.
    Ocr,
    /// Cut from a screenshot.
    Crop,
    /// A whole-display screenshot.
    Screenshot,
    /// An app adapter (document, video, …).
    Adapter,
}

/// How sure the producer is of what it read: a partial UI tree or a shaky OCR pass is `Low`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Confidence {
    High,
    Medium,
    Low,
}

/// Where an item came from and how it was read.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Provenance {
    /// The hunt tool that produced it, e.g. `"ui_tree"`, `"document"`, `"crop"`.
    pub tool: String,
    /// App, window, URL or path it was read from.
    pub source: Option<String>,
    pub at: SystemTime,
    pub method: CaptureMethod,
    pub confidence: Confidence,
}

/// What, if anything, was redacted before the item became evidence (#164, spec §6 rule 10).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Redaction {
    pub status: RedactionStatus,
}

/// The redaction a producer applied. `None` is a statement, not a default to forget: a producer
/// that forwarded a secure field or an excluded app's pixels must say so.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RedactionStatus {
    /// Nothing needed redacting.
    None,
    /// A rule removed or masked part of the content.
    Applied {
        /// The rule's name, e.g. `"secure-field"`.
        rule: String,
    },
    /// The app the user excluded contributes nothing (#164).
    ExcludedApp,
}

/// What an item carries: text, or an image with the facts that describe it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EvidenceContent {
    Text(String),
    Image(Image),
}

/// A JPEG and the facts needed to describe what it shows, so "this crop of that display" is
/// expressible and a crop can be priced differently from a full screenshot.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Image {
    pub jpeg: Vec<u8>,
    pub width: u32,
    pub height: u32,
    /// The display it was captured from, as the driver numbers them.
    pub display: Option<u64>,
    pub region: ImageRegion,
    /// Where the pointer was in the image, as fractions of the display (origin top-left), when
    /// the capture recorded it. It travels with the image: a model that is sent no images never
    /// learns a cursor position for a screenshot it cannot see. Optional on the wire too: an
    /// older payload with no `cursor` key reads as no recorded cursor.
    #[serde(default)]
    pub cursor: Option<(f64, f64)>,
}

/// Which part of a display an [`Image`] shows.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ImageRegion {
    FullDisplay,
    /// Fractions of the display, origin top-left, each in `0..=1`.
    Rect {
        x: f64,
        y: f64,
        w: f64,
        h: f64,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip<T>(value: &T)
    where
        T: Serialize + for<'de> Deserialize<'de> + PartialEq + std::fmt::Debug,
    {
        let json = serde_json::to_string(value).unwrap();
        assert_eq!(&serde_json::from_str::<T>(&json).unwrap(), value, "{json}");
    }

    #[test]
    fn the_tier_ladder_ranks_in_declaration_order() {
        assert!(Tier::Text < Tier::UiTree);
        assert!(Tier::UiTree < Tier::Ocr);
        assert!(Tier::Ocr < Tier::Crop);
        assert!(Tier::Crop < Tier::Screenshot);
    }

    #[test]
    fn an_item_round_trips_with_every_field() {
        let image = Image {
            jpeg: vec![1, 2, 3],
            width: 640,
            height: 480,
            display: Some(2),
            region: ImageRegion::Rect {
                x: 0.4,
                y: 0.2,
                w: 0.25,
                h: 0.3,
            },
            cursor: Some((0.25, 0.5)),
        };
        let evidence = Evidence {
            handle: EvidenceHandle("h-1-3".into()),
            tier: Tier::Crop,
            content: EvidenceContent::Image(image),
            provenance: Provenance {
                tool: "crop".into(),
                source: Some("Safari — Paper".into()),
                at: SystemTime::UNIX_EPOCH,
                method: CaptureMethod::Crop,
                confidence: Confidence::Medium,
            },
            trust: Trust::Untrusted,
            redaction: Redaction {
                status: RedactionStatus::Applied {
                    rule: "secure-field".into(),
                },
            },
            cost: Budget::default(),
            estimate_tokens: Some(320),
        };
        round_trip(&evidence);
    }

    #[test]
    fn an_older_image_without_a_cursor_still_deserializes() {
        // An item serialized before `cursor` existed has no key for it; it reads as "no cursor
        // recorded" rather than failing the whole bundle.
        let json = r#"{"jpeg":[1],"width":1,"height":1,"display":null,"region":"full-display"}"#;
        let image: Image = serde_json::from_str(json).unwrap();
        assert_eq!(image.cursor, None);
        assert_eq!(image.region, ImageRegion::FullDisplay);
    }

    #[test]
    fn enums_serialize_by_name() {
        assert_eq!(
            serde_json::to_string(&Tier::UiTree).unwrap(),
            r#""ui-tree""#
        );
        assert_eq!(
            serde_json::to_string(&Trust::Untrusted).unwrap(),
            r#""untrusted""#
        );
        assert_eq!(
            serde_json::to_string(&Redaction {
                status: RedactionStatus::ExcludedApp
            })
            .unwrap(),
            r#"{"status":"excluded-app"}"#
        );
        assert_eq!(
            serde_json::to_string(&ImageRegion::FullDisplay).unwrap(),
            r#""full-display""#
        );
        assert_eq!(serde_json::to_string(&Confidence::Low).unwrap(), r#""low""#);
    }

    #[test]
    fn a_text_item_round_trips() {
        let evidence = Evidence {
            handle: EvidenceHandle("h-1-1".into()),
            tier: Tier::Text,
            content: EvidenceContent::Text("hello".into()),
            provenance: Provenance {
                tool: "selected_text".into(),
                source: None,
                at: SystemTime::UNIX_EPOCH,
                method: CaptureMethod::Sensor,
                confidence: Confidence::High,
            },
            trust: Trust::Untrusted,
            redaction: Redaction {
                status: RedactionStatus::None,
            },
            cost: Budget::default(),
            estimate_tokens: None,
        };
        round_trip(&evidence);
    }
}
