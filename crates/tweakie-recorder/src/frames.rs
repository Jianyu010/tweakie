//! The dense tier (ADR-0003): changed frames of the last ~10 s. A frame identical to the previous
//! one of its display is dropped, and the newest frame of each display is kept however old it is,
//! so a screen that has not changed still has a frame. The sparse tier and cursor crops come
//! later (#100).

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, VecDeque};
use std::hash::{Hash, Hasher};
use std::time::{Duration, SystemTime};

use tweakie_contracts::Frame;

/// A hard cap on top of the time window (10 s at 2 fps is 20 frames), so a wall clock that steps
/// back, which stops pruning until it catches up, cannot grow the ring without bound.
const MAX_FRAMES: usize = 64;

#[derive(Debug)]
pub(crate) struct DenseRing {
    keep: Duration,
    frames: VecDeque<Frame>,
    /// Hash of the newest frame of each display, to drop unchanged ones.
    last: HashMap<u32, u64>,
}

impl DenseRing {
    pub(crate) fn new(keep: Duration) -> Self {
        Self {
            keep,
            frames: VecDeque::new(),
            last: HashMap::new(),
        }
    }

    /// Adds `frame` unless it is identical to its display's previous frame. Returns whether it
    /// was kept.
    pub(crate) fn push(&mut self, frame: Frame) -> bool {
        let hash = digest(&frame.jpeg);
        if self.last.get(&frame.display) == Some(&hash) {
            return false;
        }
        self.last.insert(frame.display, hash);
        self.frames.push_back(frame);
        while self.frames.len() > MAX_FRAMES {
            if let Some(gone) = self.frames.pop_front()
                && !self.frames.iter().any(|f| f.display == gone.display)
            {
                // Its display has no frame left: the same picture must count as new again.
                self.last.remove(&gone.display);
            }
        }
        true
    }

    /// Drops frames older than the tier's extent, except each display's newest.
    pub(crate) fn prune(&mut self, now: SystemTime) {
        let Some(cutoff) = now.checked_sub(self.keep) else {
            return;
        };
        let newest = self.newest_per_display();
        self.frames
            .retain(|f| f.at >= cutoff || newest.get(&f.display) == Some(&f.at));
    }

    /// Frames newer than `cutoff`, oldest first, plus each display's newest frame when it is
    /// older (the screen has not changed since).
    pub(crate) fn since(&self, cutoff: SystemTime) -> Vec<Frame> {
        let newest = self.newest_per_display();
        self.frames
            .iter()
            .filter(|f| f.at >= cutoff || newest.get(&f.display) == Some(&f.at))
            .cloned()
            .collect()
    }

    pub(crate) fn clear(&mut self) {
        self.frames.clear();
        self.last.clear();
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.frames.len()
    }

    fn newest_per_display(&self) -> HashMap<u32, SystemTime> {
        let mut newest = HashMap::new();
        for f in &self.frames {
            let at = newest.entry(f.display).or_insert(f.at);
            if f.at > *at {
                *at = f.at;
            }
        }
        newest
    }
}

fn digest(bytes: &[u8]) -> u64 {
    let mut h = DefaultHasher::new();
    bytes.hash(&mut h);
    h.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tweakie_contracts::FrameTier;

    fn frame(at: SystemTime, display: u32, byte: u8) -> Frame {
        Frame {
            at,
            display,
            tier: FrameTier::Dense,
            jpeg: vec![0xFF, 0xD8, byte],
            cursor_crop: None,
        }
    }

    #[test]
    fn unchanged_frames_are_dropped_per_display() {
        let t = SystemTime::UNIX_EPOCH + Duration::from_secs(100);
        let mut ring = DenseRing::new(Duration::from_secs(10));
        assert!(ring.push(frame(t, 1, 1)));
        assert!(!ring.push(frame(t, 1, 1)), "same picture, same display");
        assert!(ring.push(frame(t, 2, 1)), "same picture, other display");
        assert!(ring.push(frame(t, 1, 2)));
        assert_eq!(ring.len(), 3);
    }

    #[test]
    fn old_frames_go_but_the_newest_of_each_display_stays() {
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(100);
        let mut ring = DenseRing::new(Duration::from_secs(10));
        ring.push(frame(t0, 1, 1));
        ring.push(frame(t0 + Duration::from_secs(1), 1, 2));
        ring.push(frame(t0 + Duration::from_secs(12), 1, 3));
        ring.prune(t0 + Duration::from_secs(13));
        assert_eq!(ring.len(), 1, "only the frame inside the last 10 s");

        // A static screen: nothing new for a minute, the last frame is still there.
        ring.prune(t0 + Duration::from_secs(80));
        let kept = ring.since(t0 + Duration::from_secs(75));
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].jpeg[2], 3);
    }

    #[test]
    fn the_ring_is_capped_even_when_pruning_cannot_run() {
        // The clock stepped back: every frame looks newer than `now`, so prune keeps them all.
        let t = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
        let mut ring = DenseRing::new(Duration::from_secs(10));
        ring.push(frame(t, 2, 0));
        for i in 0..200u32 {
            ring.push(frame(
                t + Duration::from_secs(i.into()),
                1,
                (i % 2) as u8 + 1,
            ));
        }
        ring.prune(SystemTime::UNIX_EPOCH);
        assert_eq!(ring.len(), MAX_FRAMES);
        assert_eq!(ring.frames.back().unwrap().at, t + Duration::from_secs(199));
        // Display 2's only frame went: its picture counts as new again.
        assert!(ring.push(frame(t, 2, 0)));
    }

    #[test]
    fn clear_forgets_the_last_picture_too() {
        let t = SystemTime::UNIX_EPOCH;
        let mut ring = DenseRing::new(Duration::from_secs(10));
        ring.push(frame(t, 1, 1));
        ring.clear();
        assert!(
            ring.push(frame(t, 1, 1)),
            "after a pause the same picture counts again"
        );
    }
}
