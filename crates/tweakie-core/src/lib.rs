//! Platform-independent Tweakie logic. Talks to the OS only through
//! [`tweakie_driver::OsDriver`], so it is the same on macOS and Windows.

mod capture;
mod packet;
mod time;

pub use capture::capture_context;
pub use packet::ContextPacket;
