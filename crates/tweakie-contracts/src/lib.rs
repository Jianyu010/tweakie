//! L0 boundary data types (spec §4): only the values that cross from one component to another.
//! Depends on nothing but `tweakie-common`.

mod packet;

pub use packet::ContextPacket;
