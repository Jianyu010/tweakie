//! Context capture. Talks to the OS only through [`tweakie_driver::OsDriver`], so it is the same
//! on macOS and Windows. Moves to `tweakie-tools::sensors` (#53).

mod capture;

pub use capture::capture_context;
