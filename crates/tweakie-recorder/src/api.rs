//! The facade: everything other crates may use from `tweakie-recorder`.

use std::time::Duration;

use tweakie_contracts::{AttentionClip, Issue};

#[derive(Debug, Default)]
pub struct Recorder;

impl Recorder {
    /// The last `window` of frames and events. Nothing is recorded yet: the clip is empty and
    /// carries an `Unsupported` issue.
    pub fn snapshot(&self, window: Duration) -> AttentionClip {
        let _ = window;
        AttentionClip {
            issues: vec![Issue::unsupported("recorder.snapshot")],
            ..Default::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_is_empty_with_a_note() {
        let clip = Recorder.snapshot(Duration::from_secs(5));
        assert!(clip.frames.is_empty() && clip.events.is_empty());
        assert_eq!(clip.issues, [Issue::unsupported("recorder.snapshot")]);
    }
}
