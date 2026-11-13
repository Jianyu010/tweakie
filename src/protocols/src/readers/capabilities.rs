//! The machine-readable reader capability manifest (issue #205), seeded from the exploration's
//! opener combinations in `capabilities.json`.
//!
//! The manifest answers "what can the connector expect from this content kind, opened by this
//! app, through this channel, on this platform?" It never upgrades a status: `Tested` is
//! end-to-end evidence, `Partial` is a tested but degraded channel, `Expected` shares a mechanism
//! without validation, `Untested` has no evidence, and `Unsupported` is refused.
//!
//! The data lives in [`capabilities.json`](capabilities.json) next to this module and is parsed
//! once. Parsing is fallible rather than a panic: a malformed manifest is a developer error the
//! connector receives as an [`Issue`].

use std::collections::BTreeMap;
use std::sync::OnceLock;

use contracts::{Issue, IssueKind};
use serde::{Deserialize, Serialize};

use crate::readers::report::ReaderKind;

/// The manifest's schema version.
pub const CAPABILITY_SCHEMA: &str = "tweakie.multimedia-reader.capabilities/1";

/// A platform the manifest makes a claim about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ManifestPlatform {
    Windows,
    Macos,
    Linux,
    /// A platform the driver does not name; only platform-neutral claims apply.
    Other,
    /// The claim is platform-neutral (file parsing, public HTTP, a user-provided path).
    Any,
}

impl ManifestPlatform {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Windows => "windows",
            Self::Macos => "macos",
            Self::Linux => "linux",
            Self::Other => "other",
            Self::Any => "any",
        }
    }

    /// Whether an entry for `self` applies when the current platform is `platform`.
    pub const fn applies_to(self, platform: Self) -> bool {
        matches!(self, Self::Any)
            || matches!(platform, Self::Any)
            || matches!(
                (self, platform),
                (Self::Windows, Self::Windows)
                    | (Self::Macos, Self::Macos)
                    | (Self::Linux, Self::Linux)
                    | (Self::Other, Self::Other)
            )
    }
}

/// How a reader reaches the content. A reader may use more than one channel for one opener.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AccessMode {
    /// Chrome DevTools Protocol on a browser Tweakie controls, with a private profile.
    Cdp,
    /// A browser extension that evaluates in the user's own tab.
    Extension,
    /// Windows UI Automation.
    Uia,
    /// macOS Accessibility.
    Ax,
    /// Parse a known local file.
    File,
    /// Fetch a public URL.
    Http,
    /// Windows System Media Transport Controls.
    Smtc,
    /// WASAPI loopback capture of the default render endpoint.
    Loopback,
    /// Screenshot plus OCR.
    Ocr,
    /// Read-only COM against an already-running Office/WPS instance.
    Com,
    /// A window-title heuristic, not an accessibility read.
    Title,
    /// macOS AppleScript.
    AppleScript,
    /// The URL is the result; the reader does not fetch the document.
    HttpLocator,
    /// A dedicated project connector (out of scope for the generic reader).
    ProjectConnector,
}

impl AccessMode {
    /// Whether this channel exists on `platform`. A platform-neutral opener may list channels
    /// from several platforms; callers must not plan or report one the current OS cannot run.
    pub const fn supported_on(self, platform: ManifestPlatform) -> bool {
        match platform {
            ManifestPlatform::Any => true,
            ManifestPlatform::Windows => !matches!(self, Self::Ax | Self::AppleScript),
            ManifestPlatform::Macos => {
                !matches!(self, Self::Uia | Self::Smtc | Self::Loopback | Self::Com)
            }
            ManifestPlatform::Linux | ManifestPlatform::Other => matches!(
                self,
                Self::Cdp
                    | Self::Extension
                    | Self::File
                    | Self::Http
                    | Self::Ocr
                    | Self::Title
                    | Self::HttpLocator
                    | Self::ProjectConnector
            ),
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cdp => "cdp",
            Self::Extension => "extension",
            Self::Uia => "uia",
            Self::Ax => "ax",
            Self::File => "file",
            Self::Http => "http",
            Self::Smtc => "smtc",
            Self::Loopback => "loopback",
            Self::Ocr => "ocr",
            Self::Com => "com",
            Self::Title => "title",
            Self::AppleScript => "apple-script",
            Self::HttpLocator => "http-locator",
            Self::ProjectConnector => "project-connector",
        }
    }
}

/// How much evidence exists for one opener combination.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SupportStatus {
    /// End-to-end in the exploration or in this workspace.
    Tested,
    /// Tested, but a channel or field is degraded.
    Partial,
    /// The mechanism is shared with a tested opener, but this opener was not validated.
    Expected,
    /// No evidence.
    Untested,
    /// Deliberately not supported.
    Unsupported,
}

impl SupportStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Tested => "tested",
            Self::Partial => "partial",
            Self::Expected => "expected",
            Self::Untested => "untested",
            Self::Unsupported => "unsupported",
        }
    }

    /// Whether at least one end-to-end run produced evidence.
    pub const fn is_verified(self) -> bool {
        matches!(self, Self::Tested | Self::Partial)
    }
}

/// The exploration's L1–L4 capability levels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum CapabilityLevel {
    /// Locator only: URL, file path or media id. Enough to hand the content to the agent.
    #[serde(rename = "L1")]
    L1,
    /// Position and attention: page, timestamp, selection, scroll.
    #[serde(rename = "L2")]
    L2,
    /// A bounded content window: page text, clean body, caption/transcript window, keyframe.
    #[serde(rename = "L3")]
    L3,
    /// Expandable full content behind the evidence handle.
    #[serde(rename = "L4")]
    L4,
}

impl CapabilityLevel {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::L1 => "L1",
            Self::L2 => "L2",
            Self::L3 => "L3",
            Self::L4 => "L4",
        }
    }

    /// `L1` = 1 … `L4` = 4, for comparing a promised level with a delivered one.
    pub const fn rank(self) -> u8 {
        match self {
            Self::L1 => 1,
            Self::L2 => 2,
            Self::L3 => 3,
            Self::L4 => 4,
        }
    }
}

/// One content kind's general shape: accepted formats and the field-to-level table every opener
/// narrows with `provides`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContentCapability {
    pub kind: ReaderKind,
    pub formats: Vec<String>,
    pub fields: BTreeMap<String, CapabilityLevel>,
    pub openers: Vec<OpenerCapability>,
}

/// One `content × opener × access × platform × status` combination. `provides` is the exact set
/// of fields this opener can return, at the level it can return them; it may be narrower than
/// the content kind's general [`ContentCapability::fields`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenerCapability {
    /// The process or family name, optionally several separated by `|`, or `any`.
    pub app: String,
    /// A human-readable opener name for diagnostics and UI.
    pub name: String,
    pub platform: ManifestPlatform,
    pub access: Vec<AccessMode>,
    pub status: SupportStatus,
    /// Field name → highest capability level observed or expected for this opener.
    #[serde(default)]
    pub provides: BTreeMap<String, CapabilityLevel>,
    #[serde(default)]
    pub notes: Option<String>,
}

impl OpenerCapability {
    /// Whether this entry names `app` (a process name and/or a display name). `any` always
    /// applies; `a.exe|b.exe` matches either exact name. Matching is ASCII case-insensitive.
    pub fn matches_app(&self, app: &str) -> bool {
        let app = app.trim();
        self.app.eq_ignore_ascii_case("any")
            || self.name.eq_ignore_ascii_case(app)
            || self.app.eq_ignore_ascii_case(app)
            || self
                .app
                .split('|')
                .any(|candidate| candidate.trim().eq_ignore_ascii_case(app))
    }

    pub fn uses(&self, access: AccessMode) -> bool {
        self.access.contains(&access)
    }

    /// Whether at least one of this entry's channels can run on `platform`. A platform-neutral
    /// entry that lists only Windows channels is not an answer on macOS or Linux.
    pub fn available_on(&self, platform: ManifestPlatform) -> bool {
        // A deliberate refusal is an answer, not missing data: keep an `unsupported` row visible
        // on the platform it refuses so a caller sees the refusal instead of an empty status
        // list (#240 review).
        self.platform.applies_to(platform)
            && (self.status == SupportStatus::Unsupported
                || self
                    .access
                    .iter()
                    .any(|access| access.supported_on(platform)))
    }
}

/// Whether a platform has been exercised at all.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlatformSupport {
    pub tested: bool,
    pub notes: String,
}

/// The full manifest: platform evidence, adapter order, limitations, and the content matrix.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityManifest {
    pub schema: String,
    pub generated_at: String,
    pub platforms: BTreeMap<String, PlatformSupport>,
    pub capability_levels: BTreeMap<String, String>,
    /// From most specific to the last-resort fallback.
    pub recommended_adapter_order: Vec<String>,
    pub limitations: Vec<String>,
    pub content: Vec<ContentCapability>,
}

impl CapabilityManifest {
    pub fn content(&self, kind: ReaderKind) -> Option<&ContentCapability> {
        self.content.iter().find(|entry| entry.kind == kind)
    }

    pub fn openers(&self, kind: ReaderKind) -> &[OpenerCapability] {
        self.content(kind)
            .map(|entry| entry.openers.as_slice())
            .unwrap_or(&[])
    }

    /// Every opener entry for `kind`, `app` and `platform`, in manifest order. The caller decides
    /// whether `Expected`/`Untested` is good enough for its current need.
    pub fn lookup(
        &self,
        kind: ReaderKind,
        app: &str,
        platform: ManifestPlatform,
    ) -> Vec<&OpenerCapability> {
        self.openers(kind)
            .iter()
            .filter(|opener| opener.matches_app(app) && opener.available_on(platform))
            .collect()
    }

    /// The first opener entry that matches all four axes. Specific entries precede `any` entries
    /// in the manifest, so a dedicated adapter wins over the platform-neutral fallback.
    pub fn find(
        &self,
        kind: ReaderKind,
        app: &str,
        platform: ManifestPlatform,
        access: AccessMode,
    ) -> Option<&OpenerCapability> {
        if !access.supported_on(platform) {
            return None;
        }
        self.openers(kind).iter().find(|opener| {
            opener.matches_app(app) && opener.available_on(platform) && opener.uses(access)
        })
    }
}

static MANIFEST: OnceLock<Result<CapabilityManifest, String>> = OnceLock::new();

/// Parse the embedded manifest once. A malformed manifest is reported as an [`Issue`] rather
/// than panicking a caller or hiding the problem behind an empty table.
pub fn capability_manifest() -> Result<&'static CapabilityManifest, Issue> {
    match MANIFEST.get_or_init(|| {
        serde_json::from_str(include_str!("capabilities.json")).map_err(|error| error.to_string())
    }) {
        Ok(manifest) => Ok(manifest),
        Err(error) => Err(Issue::new(
            IssueKind::Failed,
            format!("reader capability manifest is invalid: {error}"),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest() -> &'static CapabilityManifest {
        capability_manifest().expect("embedded manifest parses")
    }

    #[test]
    fn the_manifest_parses_with_its_schema_and_platforms() {
        let manifest = manifest();
        assert_eq!(manifest.schema, CAPABILITY_SCHEMA);
        for platform in ["windows", "macos", "linux"] {
            assert!(
                manifest.platforms.contains_key(platform),
                "missing platform {platform}"
            );
        }
        assert!(manifest.platforms["windows"].tested);
        assert!(!manifest.platforms["macos"].tested);
        assert!(!manifest.platforms["linux"].tested);
        for (level, description) in &manifest.capability_levels {
            assert!(matches!(level.as_str(), "L1" | "L2" | "L3" | "L4"));
            assert!(!description.trim().is_empty());
        }
    }

    #[test]
    fn the_seed_has_all_six_kinds_and_forty_six_openers() {
        let manifest = manifest();
        assert_eq!(manifest.content.len(), 6);
        for kind in [
            ReaderKind::Pdf,
            ReaderKind::WebPage,
            ReaderKind::Video,
            ReaderKind::Audio,
            ReaderKind::Document,
            ReaderKind::ScreenText,
        ] {
            let content = manifest.content(kind).expect("kind is present");
            assert!(!content.formats.is_empty(), "{kind:?} formats");
            assert!(!content.fields.is_empty(), "{kind:?} fields");
            assert!(!content.openers.is_empty(), "{kind:?} openers");
        }
        let total: usize = manifest.content.iter().map(|c| c.openers.len()).sum();
        assert_eq!(total, 46);
    }

    #[test]
    fn chrome_cdp_is_tested_and_other_chromium_is_expected() {
        let manifest = manifest();
        for kind in [
            ReaderKind::Pdf,
            ReaderKind::WebPage,
            ReaderKind::Video,
            ReaderKind::Audio,
        ] {
            let chrome = manifest
                .find(
                    kind,
                    "chrome.exe",
                    ManifestPlatform::Windows,
                    AccessMode::Cdp,
                )
                .unwrap_or_else(|| panic!("Chrome CDP row missing for {kind:?}"));
            assert_eq!(chrome.status, SupportStatus::Tested, "{kind:?}");
            let edge = manifest
                .find(
                    kind,
                    "msedge.exe",
                    ManifestPlatform::Windows,
                    AccessMode::Cdp,
                )
                .unwrap_or_else(|| panic!("Edge CDP row missing for {kind:?}"));
            assert_eq!(edge.status, SupportStatus::Expected, "{kind:?}");
        }
    }

    #[test]
    fn a_deliberate_refusal_stays_visible_on_its_platform() {
        let linux = manifest().lookup(ReaderKind::ScreenText, "any", ManifestPlatform::Linux);
        assert_eq!(linux.len(), 1, "{linux:?}");
        assert_eq!(linux[0].status, SupportStatus::Unsupported);
        assert!(
            linux[0]
                .notes
                .as_deref()
                .unwrap_or_default()
                .to_lowercase()
                .contains("unsupported on linux")
        );

        let windows = manifest().lookup(ReaderKind::ScreenText, "any", ManifestPlatform::Windows);
        assert_eq!(windows.len(), 1, "{windows:?}");
        assert_eq!(windows[0].status, SupportStatus::Expected);
    }

    #[test]
    fn every_provided_field_is_declared_by_its_content_kind() {
        for content in &manifest().content {
            for opener in &content.openers {
                for field in opener.provides.keys() {
                    assert!(
                        content.fields.contains_key(field),
                        "{:?} / {} provides undeclared field {field}",
                        content.kind,
                        opener.name
                    );
                }
            }
        }
    }

    #[test]
    fn every_opener_states_all_required_axes() {
        let manifest = manifest();
        for content in &manifest.content {
            for opener in &content.openers {
                let where_ = format!("{:?} / {}", content.kind, opener.name);
                assert!(!opener.app.trim().is_empty(), "{where_}: app");
                assert!(!opener.name.trim().is_empty(), "{where_}: name");
                assert!(!opener.access.is_empty(), "{where_}: access");
                assert!(!opener.provides.is_empty(), "{where_}: provides");
                for field in opener.provides.keys() {
                    assert!(!field.trim().is_empty(), "{where_}: empty field name");
                }
                // Reaching this point means serde accepted the platform/status/level names
                // through their enums; the string forms are what a consumer sees.
                assert!(!opener.platform.as_str().is_empty());
                assert!(!opener.status.as_str().is_empty());
            }
        }
    }

    #[test]
    fn adapter_order_starts_specific_and_ends_with_the_fallback() {
        let order = &manifest().recommended_adapter_order;
        assert_eq!(order.len(), 6);
        assert!(order[0].contains("specific"));
        assert!(order[5].contains("ocr"));
        assert!(order.iter().any(|step| step.contains("cdp")));
        assert!(order.iter().any(|step| step.contains("uia")));
    }

    #[test]
    fn a_tested_opener_is_found_by_all_axes() {
        let manifest = manifest();
        let opener = manifest
            .find(
                ReaderKind::Pdf,
                "chrome.exe",
                ManifestPlatform::Windows,
                AccessMode::Cdp,
            )
            .expect("Chrome PDF over CDP is in the seed");
        assert_eq!(opener.status, SupportStatus::Tested);
        assert_eq!(opener.provides["current_page"], CapabilityLevel::L2);
        assert_eq!(opener.provides["page_text"], CapabilityLevel::L3);
    }

    #[test]
    fn the_platform_neutral_file_fallback_is_found() {
        let opener = manifest()
            .find(
                ReaderKind::Pdf,
                "any",
                ManifestPlatform::Linux,
                AccessMode::File,
            )
            .expect("user-provided file path");
        assert_eq!(opener.platform, ManifestPlatform::Any);
        assert_eq!(opener.provides["locator"], CapabilityLevel::L1);
        assert_eq!(opener.provides["full_text"], CapabilityLevel::L4);
    }

    #[test]
    fn a_windows_only_opener_does_not_match_macos() {
        assert!(
            manifest()
                .find(
                    ReaderKind::Pdf,
                    "chrome.exe",
                    ManifestPlatform::Macos,
                    AccessMode::Cdp,
                )
                .is_none()
        );
    }

    #[test]
    fn lookup_returns_every_matching_entry_in_order() {
        let openers: Vec<_> = manifest()
            .lookup(
                ReaderKind::Document,
                "winword.exe",
                ManifestPlatform::Windows,
            )
            .into_iter()
            .filter(|opener| opener.uses(AccessMode::Com))
            .collect();
        assert_eq!(openers.len(), 1);
        assert_eq!(openers[0].name, "Microsoft Word COM");
        assert_eq!(openers[0].status, SupportStatus::Tested);
    }

    #[test]
    fn specific_openers_precede_the_generic_file_parser() {
        let openers = manifest().lookup(
            ReaderKind::Document,
            "winword.exe",
            ManifestPlatform::Windows,
        );
        assert_eq!(openers[0].app, "winword.exe");
        assert_eq!(openers.last().unwrap().app, "any");
    }

    #[test]
    fn an_unknown_platform_is_its_own_vocabulary() {
        assert_eq!(ManifestPlatform::Other.as_str(), "other");
        assert!(ManifestPlatform::Other.applies_to(ManifestPlatform::Other));
        assert!(!ManifestPlatform::Other.applies_to(ManifestPlatform::Windows));
        assert!(!ManifestPlatform::Windows.applies_to(ManifestPlatform::Other));
    }

    #[test]
    fn a_document_file_parser_is_reachable_by_a_real_app_name() {
        let opener = manifest()
            .find(
                ReaderKind::Document,
                "notepad.exe",
                ManifestPlatform::Windows,
                AccessMode::File,
            )
            .expect("the platform-neutral file parser serves any opener");
        assert_eq!(opener.name, "TXT/MD/DOCX/XLSX/PPTX parser");
        assert_eq!(opener.status, SupportStatus::Tested);
    }

    #[test]
    fn a_platform_neutral_entry_does_not_answer_for_an_impossible_channel() {
        assert!(
            manifest()
                .find(
                    ReaderKind::Audio,
                    "Spotify",
                    ManifestPlatform::Linux,
                    AccessMode::Smtc,
                )
                .is_none()
        );
        let safari = manifest().lookup(ReaderKind::Audio, "Safari", ManifestPlatform::Windows);
        assert!(
            safari.iter().all(|opener| opener.app != "Safari"),
            "Safari audio is a macOS entry, not a Windows one"
        );
    }

    #[test]
    fn an_opener_can_be_found_by_its_display_name() {
        let opener = manifest()
            .find(
                ReaderKind::Pdf,
                "Google Chrome (built-in PDF viewer)",
                ManifestPlatform::Windows,
                AccessMode::Cdp,
            )
            .expect("the display name names the opener");
        assert_eq!(opener.app, "chrome.exe");
    }

    #[test]
    fn access_modes_state_where_they_can_run() {
        assert!(AccessMode::Uia.supported_on(ManifestPlatform::Windows));
        assert!(!AccessMode::Uia.supported_on(ManifestPlatform::Macos));
        assert!(AccessMode::Ax.supported_on(ManifestPlatform::Macos));
        assert!(!AccessMode::Ax.supported_on(ManifestPlatform::Windows));
        assert!(AccessMode::Cdp.supported_on(ManifestPlatform::Linux));
        assert!(!AccessMode::Smtc.supported_on(ManifestPlatform::Linux));
    }

    #[test]
    fn status_and_level_ordering_is_explicit() {
        assert!(SupportStatus::Tested < SupportStatus::Untested);
        assert!(SupportStatus::Partial.is_verified());
        assert!(!SupportStatus::Expected.is_verified());
        assert!(CapabilityLevel::L1 < CapabilityLevel::L4);
        assert_eq!(CapabilityLevel::L3.rank(), 3);
    }
}
