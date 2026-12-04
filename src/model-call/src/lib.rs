//! L3 Agent Bridge (spec §3, issue #50): opens a session with the agent backend and streams its
//! answer. Tweakie owns context; providers own the thinking.
//!
//! Port of `Sources/TweakieCore/Agent`: the Anthropic Messages API over SSE and the local
//! `claude` CLI in headless mode (`backends`), and the shared prompt (`prompt`). Conversation
//! history lives in `media-manager`. Nothing here touches the OS beyond files, processes and
//! HTTP; secrets come from the caller (the app reads them through `OsDriver::secret_get`).
//! [`api`] is the only public surface.

pub mod api;

mod backends;
mod check;
mod http;
mod model;
mod process_tree;
mod prompt;
mod render;
mod stream;
mod tools;
