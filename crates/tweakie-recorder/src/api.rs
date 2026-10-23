//! The facade: everything other crates may use from `tweakie-recorder`.

use std::time::{Duration, SystemTime};

use tweakie_common::Cancel;
use tweakie_contracts::{AttentionClip, AttentionTail, Issue, TailKind};

#[derive(Debug, Default)]
pub struct Recorder;

impl Recorder {
    /// The last `window` of every tier (dense and sparse frames, events), frozen now: the before
    /// part of an ask. Nothing is
    /// recorded yet: the clip is empty and carries an `Unsupported` issue.
    pub fn snapshot(&self, window: Duration) -> AttentionClip {
        let _ = window;
        AttentionClip {
            issues: vec![Issue::unsupported("recorder.snapshot")],
            ..Default::default()
        }
    }

    /// The `length` after focus left Tweakie at `left_at`, returned once it has been recorded or
    /// `cancel` fires (the Runtime cancels when focus comes back to Tweakie); a cancelled tail
    /// keeps what was recorded before. `kind` says whether the Runtime sends it with this ask or keeps it for the
    /// next turn (ADR-0003). It blocks for up to `length`: the Runtime calls it on a blocking task
    /// (`spawn_blocking`), never on an async worker. Nothing is recorded yet: the tail is empty
    /// with an `Unsupported` issue.
    pub fn tail(
        &self,
        kind: TailKind,
        left_at: SystemTime,
        length: Duration,
        cancel: Cancel,
    ) -> AttentionTail {
        let _ = (length, cancel);
        AttentionTail {
            kind,
            left_at,
            returned_to: None,
            frames: Vec::new(),
            events: Vec::new(),
            issues: vec![Issue::unsupported("recorder.tail")],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_is_empty_with_a_note() {
        let clip = Recorder.snapshot(Duration::from_secs(5));
        assert!(clip.frames.is_empty() && clip.events.is_empty() && clip.tail.is_none());
        assert_eq!(clip.issues, [Issue::unsupported("recorder.snapshot")]);
    }

    #[test]
    fn tail_is_empty_with_a_note() {
        let tail = Recorder.tail(
            TailKind::Return,
            SystemTime::now(),
            Duration::from_millis(1500),
            Cancel::default(),
        );
        assert!(tail.frames.is_empty() && tail.events.is_empty() && tail.returned_to.is_none());
        assert_eq!(tail.issues, [Issue::unsupported("recorder.tail")]);
    }
}
