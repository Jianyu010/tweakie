//! The facade: everything other crates may use from `ambient-rt`. `start(trigger)`,
//! `events()`, `confirm(ticket)` and `cancel()` (#50) replace it as the runtime grows.

pub use crate::attention::attach_attention;
pub use crate::behavior_engine::{BehaviorEngine, GeometrySnapshot, GeometrySource, WindowFrame};
pub use crate::diff::DiffBaseline;
pub use crate::hunt::{HuntInput, expand, fallback, hunt};
pub use crate::lanes::Lane;
pub use crate::presentation::{
    AnalysisResult, ArbiterOutput, HighlightRequest, PresentationArbiter,
};
pub use crate::session::{PanelState, Session, TurnView};
pub use crate::tails::{GRACE, PostTail, TAIL_LENGTH, TailSource, Tails, WATCH_LIMIT};
pub use crate::wiring::system_proxy;
pub use common::Cancel;
