//! L2 hunt tools (spec §3, issue #50): the registry of read-only tools the Hunter plans with.
//! [`api`] is the only public surface. Today it holds the sensors that capture context through
//! [`driver::OsDriver`], the Quick lane's sensor set; the registry, manifests and the
//! other tool families are not built yet.

pub mod api;

mod adapters;
mod cdp;
mod fetchers;
mod manifest;
mod media;
mod readers;
mod sensors;
mod ui_tree;
