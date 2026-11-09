use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// A cancel token that flows down with every facade call (spec §6 rule 9). Clones share one flag:
/// the caller keeps one and cancels it, callees check theirs.
#[derive(Debug, Clone, Default)]
pub struct Cancel(Arc<AtomicBool>);

impl Cancel {
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clones_share_the_flag() {
        let caller = Cancel::default();
        let callee = caller.clone();
        assert!(!callee.is_cancelled());
        caller.cancel();
        assert!(callee.is_cancelled());
    }
}
