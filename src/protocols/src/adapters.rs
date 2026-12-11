//! Per-app live adapters (Office, WPS, Notepad) and their position providers. The PDF file
//! reader lives in `readers/pdf.rs` (#229); the live adapters are #234–#236.
//!
//! An adapter implements `readers::position::DocumentPositionProvider` and never imports the
//! document-family reader that consumes it.

pub(crate) mod browser;
pub(crate) mod dispatch;
pub(crate) mod live;
pub(crate) mod notepad;
pub(crate) mod office;
pub(crate) mod word_live;
pub(crate) mod workspace;
pub(crate) mod wps;
