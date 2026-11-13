//! The controlled Chromium channel for the PDF, web, video and audio readers (issue #227).
//!
//! One private headless browser, target discovery on its loopback DevTools port, and a small
//! read-only page handle. The channel never touches the user's browser profile, tabs, history or
//! cookies, never scans for a debug port, and declares `MutatesShadowView` because it starts and
//! drives a browser process of its own. Every command has a hard deadline and observes a
//! [`common::Cancel`]; Linux returns [`CdpError::Unsupported`].

mod browser;
mod endpoint;
mod error;
mod http;
mod snapshot;
mod ws;

pub use browser::{BrowserOptions, ChromiumFamily, ControlledBrowser};
pub use endpoint::{CDP_TOOL, CdpEndpoint, CdpPage, CdpTarget, cdp_manifest};
pub use error::CdpError;
pub use snapshot::{
    MAX_LINKS, MAX_PAGE_TEXT_CHARS, MAX_VIEWPORT_TEXT_CHARS, MediaElement, MediaState, PageLink,
    PageSnapshot, PdfPosition, TextTrack, Viewport,
};

#[cfg(test)]
mod tests {
    use common::Cancel;
    use contracts::SideEffect;

    use super::*;

    #[test]
    fn the_channel_declares_a_shadow_view_mutation() {
        let manifest = cdp_manifest();
        assert_eq!(manifest.name, CDP_TOOL);
        assert_eq!(manifest.side_effect, SideEffect::MutatesShadowView);
    }

    #[test]
    fn navigation_accepts_documents_and_refuses_privileged_schemes() {
        for url in [
            "https://example.com",
            "http://example.com",
            "file:///tmp/a.pdf",
            "data:text/html,hello",
            "about:blank",
        ] {
            assert!(super::endpoint::is_document_url(url), "{url}");
        }
        for url in [
            "javascript:alert(1)",
            "chrome://settings",
            "devtools://devtools/bundled/inspector.html",
        ] {
            assert!(!super::endpoint::is_document_url(url), "{url}");
        }
    }

    /// Optional live evidence. Run only when a Chromium browser is installed:
    /// `cargo test -p protocols live_chrome_reads_a_page -- --ignored`.
    #[test]
    #[ignore = "starts a local headless Chromium"]
    fn live_chrome_reads_a_page() {
        let cancel = Cancel::default();
        let browser = ControlledBrowser::launch(BrowserOptions::default(), &cancel)
            .expect("a controlled Chromium browser");
        assert!(browser.profile_dir().join("DevToolsActivePort").is_file());
        let url = "data:text/html,%3Ctitle%3ECD%20probe%3C/title%3E%3Cbody%3Ehello%20%3Ca%20href%3D%22https%3A%2F%2Fexample.com%22%3Elink%3C/a%3E%3C/body%3E";
        let mut page = browser.open(url, &cancel).expect("a controlled tab");
        let snapshot = page.snapshot(&cancel).expect("a page snapshot");
        assert_eq!(snapshot.title, "CD probe");
        assert!(snapshot.text.contains("hello"), "{:?}", snapshot.text);
        assert_eq!(snapshot.links.len(), 1);
        assert_eq!(snapshot.links[0].href, "https://example.com/");
    }
}
