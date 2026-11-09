use std::sync::Arc;

use contracts::{ActMode, ActionOutcome, ActionRequest, ContextPacket};

/// The action engine registry (`engines`), which calls Guard on every invoke.
pub trait EngineRegistryPort: Send + Sync {
    fn invoke(&self, request: &ActionRequest, mode: ActMode) -> ActionOutcome;
}

/// The L2 sensors (`protocols`) the Verifier senses through, never the Hunter.
pub trait SensorPort: Send + Sync {
    fn capture(&self) -> ContextPacket;
}

/// What the composition root injects.
#[derive(Clone)]
pub struct Ports {
    pub engines: Arc<dyn EngineRegistryPort>,
    pub sensors: Arc<dyn SensorPort>,
}
