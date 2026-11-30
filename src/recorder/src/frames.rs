//! The frame tiers (ADR-0003).
//!
//! - **Dense**: changed frames of the last ~10 s. A frame identical to the previous one of its
//!   display is dropped, and the newest frame of each display is kept however old it is, so a
//!   screen that has not changed still has a frame. A frame of the display under the cursor also
//!   carries a full-resolution crop around the cursor; when the screen did not change but the
//!   pointer moved, the newest stored frame takes the new crop, so it points where the pointer is.
//! - **Sparse**: the last ~3 min, only frames tied to an event. A dense frame leaving the 10 s
//!   window moves here, retagged [`FrameTier::Sparse`], when it is tied; otherwise it is dropped.
//!   Its extent counts from when the frame stopped being on screen (its display's next frame),
//!   not from when it was taken: a screen that stayed unchanged for 5 min and was left a second
//!   ago is the screen the user just left.
//!
//! **Tied**: a frame is tied to an event when it is its display's newest frame at or before the
//! event's moment, so it shows the screen as it was then. The moment of a focus change or a click
//! is when it happened. The moment of a run of scrolls is when it settled: 1 s after its last
//! scroll, with no scroll, focus change or click in that second, so the frame shows where the
//! scrolling stopped (a switch or click inside the second ties its own frame instead); a run
//! that has not settled yet has no moment (its frame is still its display's newest, so nothing
//! is lost). Selection and URL changes tie nothing.
//!
//! - **Keyframes** (`Keyframes` policy): up to four stable screens, sampled once per
//!   `keyframe_interval`. A sample is kept when its display showed the same picture at the
//!   previous sample. A screen that changed only slightly (a taskbar clock, a blinking caret)
//!   updates the display's newest keyframe in place; a genuinely different screen takes a slot
//!   of its own, so the chart the user scrolled past survives the scroll.
//!
//! **Cap and budget**: the sparse tier holds at most ~60 frames, and all frames of both tiers
//! fit ~15 MB (the dense tier first). Past either, the sparse tier is thinned: other displays'
//! frames first, oldest first ("the main display" is the one under the cursor; when that is
//! unknown, the one of the newest frame), then the main display's frames evenly: the frame whose
//! removal leaves the smallest gap goes, the oldest on a tie, and the oldest and newest stay, so
//! a busy 3 min keeps its whole span.

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, VecDeque};
use std::hash::{Hash, Hasher};
use std::time::{Duration, SystemTime};

use contracts::{Frame, FrameTier};

/// Which frame track the Recorder runs (spec §5.1, plan S5-3/S5-4, #412). `NoFrames` takes no
/// rolling screenshots at all: the event track and the text ring still record, and the ask still
/// captures the current screen, so the background cost is only their cost. `Keyframes` samples
/// slowly and keeps only up to four stable keyframes (spec §9 keyframe branch), enough for "the
/// chart I just scrolled past"; it is opt-in visual memory, not the default. `Legacy` is
/// ADR-0003's dense and sparse tiers, kept as the rollback until #332 removes it. Events and
/// bodies are unaffected by any of them, so switching does not change what the Recorder
/// remembers besides pixels.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum FramePolicy {
    /// Dense changed frames and sparse event-tied frames, as ADR-0003 describes.
    Legacy,
    /// No dense/sparse track; up to four stable keyframes.
    Keyframes,
    /// No rolling screenshots: events and bodies only (the default since #412).
    #[default]
    NoFrames,
}

impl FramePolicy {
    /// Whether this policy records the dense/sparse track.
    pub(crate) fn records_frames(self) -> bool {
        matches!(self, FramePolicy::Legacy)
    }

    /// Whether this policy samples rolling screenshots for stable keyframes.
    pub(crate) fn samples_keyframes(self) -> bool {
        matches!(self, FramePolicy::Keyframes)
    }

    /// Whether this policy touches the screen at all behind an ask.
    pub(crate) fn captures_frames(self) -> bool {
        self.records_frames() || self.samples_keyframes()
    }
}

/// A hard cap on top of the time window (10 s at 2 fps is 20 frames), so a wall clock that steps
/// back, which stops pruning until it catches up, cannot grow the ring without bound.
const MAX_FRAMES: usize = 64;

/// The most frames the sparse tier holds.
const SPARSE_CAP: usize = 60;

/// The bytes all frames of both tiers may take.
const BUDGET: usize = 15 * 1024 * 1024;

/// The most stable keyframes the `Keyframes` policy keeps (spec §9 keyframe branch): enough to cover
/// the screens of the last few windows or scroll positions without a dense track.
const KEYFRAME_CAP: usize = 4;

/// The bytes the keyframes may take, about one MiB across four downscaled screens.
const KEYFRAME_BUDGET: usize = 1024 * 1024;

/// The longest a keyframe stays after it was last on screen. The widest snapshot window (the
/// event track's ~30 min) cannot reach further back, so an older keyframe would only hold a slot
/// a newer stable screen could use.
const KEYFRAME_MAX_AGE: Duration = Duration::from_secs(30 * 60);

/// Both tiers. Each display's newest frame is always dense.
#[derive(Debug)]
pub(crate) struct Frames {
    dense: DenseRing,
    sparse: SparseRing,
    budget: usize,
    /// The `Keyframes` policy's stable screens, oldest first by when each was last on screen, at most
    /// [`KEYFRAME_CAP`]. A still screen's moment moves forward with each confirmed sample; a
    /// screen the user left keeps the moment they left it.
    keyframes: VecDeque<Keyframe>,
    keyframe_bytes: usize,
    /// Per display, the digest of its last keyframe sample. Two identical samples in a row mean
    /// the screen has been still for one keyframe interval, so it is worth keeping.
    keyframe_samples: HashMap<u64, u64>,
}

impl Frames {
    pub(crate) fn new(dense: Duration, sparse: Duration) -> Self {
        Self {
            dense: DenseRing::new(dense),
            sparse: SparseRing::new(sparse, SPARSE_CAP),
            budget: BUDGET,
            keyframes: VecDeque::new(),
            keyframe_bytes: 0,
            keyframe_samples: HashMap::new(),
        }
    }

    /// Adds `frame` to the dense tier unless it is identical to its display's previous frame.
    /// Returns whether it was kept; a duplicate that carries a crop still refreshes that
    /// display's newest frame's crop (the pointer moved over a screen that did not change), and
    /// one without a crop leaves it alone.
    pub(crate) fn push(&mut self, frame: Frame) -> bool {
        self.dense.push(frame)
    }

    /// Ages dense frames out at `now`: those tied to one of `moments` (see the module docs) move
    /// to the sparse tier, the rest are dropped. Then enforces the sparse tier's extent, cap and
    /// the byte budget. The display under the cursor is kept first; when it is unknown, the
    /// display of the newest frame is used.
    pub(crate) fn prune(&mut self, now: SystemTime, moments: &[SystemTime], main: Option<u64>) {
        // A keyframe's `at` is when it was last on screen: one that left longer ago than any
        // clip can reach is dead weight. Drop it so its slot can hold a current screen.
        let oldest = now
            .checked_sub(KEYFRAME_MAX_AGE)
            .unwrap_or(SystemTime::UNIX_EPOCH);
        self.keyframes.retain(|kept| kept.frame.at >= oldest);
        self.keyframe_bytes = self.keyframes.iter().map(keyframe_size).sum();
        for (until, mut frame) in self.dense.prune(now, moments) {
            frame.tier = FrameTier::Sparse;
            self.sparse.frames.push(Shown { until, frame });
        }
        // A display's newest frame can stay dense long after other displays' frames aged out,
        // and the clock can step back: keep the tier oldest first for `thin`.
        self.sparse.frames.sort_by_key(|s| s.frame.at);
        self.sparse.prune(now);
        let room = self.budget.saturating_sub(self.dense.bytes());
        self.sparse
            .thin(main.or_else(|| self.dense.main_display()), room);
    }

    /// Both tiers' frames on screen at or after `cutoff`, oldest first: dense frames newer than
    /// it plus each display's newest frame (the screen has not changed since), and sparse frames
    /// that stopped being on screen at or after it.
    pub(crate) fn since(&self, cutoff: SystemTime) -> Vec<Frame> {
        let mut out: Vec<Frame> = self
            .sparse
            .frames
            .iter()
            .filter(|s| s.until >= cutoff)
            .map(|s| s.frame.clone())
            .chain(self.dense.since(cutoff))
            .chain(
                self.keyframes
                    .iter()
                    .filter(|kept| kept.frame.at >= cutoff)
                    .map(|kept| kept.frame.clone()),
            )
            .collect();
        out.sort_by_key(|f| f.at);
        out
    }

    /// Whether offering this capture would compare against a held keyframe, the one moment
    /// similarity is needed. Read-only and cheap; the caller decodes the new picture's grid
    /// outside the buffer lock and passes it to [`Frames::sample_keyframe`].
    pub(crate) fn sample_settles(&self, display: u64, jpeg: &[u8]) -> bool {
        let hash = digest(jpeg);
        self.keyframe_samples.get(&display) == Some(&hash)
            && !self
                .keyframes
                .iter()
                .any(|kept| kept.frame.display == display && digest(&kept.frame.jpeg) == hash)
    }

    /// Offers one frame sampled under the `Keyframes` policy. It becomes a keyframe only when its
    /// display showed the same picture at the previous sample, so a screen that is scrolling or
    /// otherwise changing never displaces the last stable screen. A stable change that only
    /// flickered updates the display's newest keyframe in place; one that is a different view
    /// takes its own slot. `grid` is the frame's coarse luma grid when the caller already
    /// decoded it (see [`screen_grid`]); without it the frame is decoded here. Returns whether a
    /// new slot was taken.
    pub(crate) fn sample_keyframe(&mut self, frame: Frame, grid: Option<Vec<u8>>) -> bool {
        let hash = digest(&frame.jpeg);
        let display = frame.display;
        if self.keyframe_samples.insert(display, hash) != Some(hash) {
            return false;
        }
        // The same picture again: the screen has been still for one interval, so it is the key
        // frame already held, confirmed on screen at this later moment. Refresh when it was last
        // seen (and keep the ring oldest first), so a screen the user keeps reading never ages
        // out of a clip; a screen that changed and returned is matched by similarity below.
        if let Some(index) = self
            .keyframes
            .iter()
            .position(|kept| kept.frame.display == display && digest(&kept.frame.jpeg) == hash)
        {
            if let Some(mut kept) = self.keyframes.remove(index) {
                kept.frame.at = frame.at;
                self.keyframes.push_back(kept);
            }
            return false;
        }
        let grid = grid.or_else(|| screen_grid(&frame.jpeg));
        // The changed screen settled for one interval. Compare it with every keyframe the display
        // holds, newest first: a view that only flickered (a taskbar clock, a blinking caret, a
        // slow animation) is the screen it matches, so it updates that keyframe in place rather
        // than taking a slot. The comparison must cover every held screen, not just the newest:
        // the user can scroll back to a view they left, its clock since ticked, and it would
        // otherwise be stored twice. A genuinely different view (a scroll to a new page) takes
        // its own slot, so the earlier screen survives (S4-2 scenario 2).
        let flicker = self.keyframes.iter().rposition(|kept| {
            kept.frame.display == display && same_view(kept.grid.as_deref(), grid.as_deref())
        });
        if let Some(index) = flicker {
            if let Some(mut kept) = self.keyframes.remove(index) {
                self.keyframe_bytes = self
                    .keyframe_bytes
                    .saturating_sub(keyframe_size(&kept))
                    .saturating_add(size(&frame));
                kept.frame = frame;
                kept.grid = grid;
                self.keyframes.push_back(kept);
            }
            self.enforce_keyframe_budget();
            return false;
        }
        self.keyframe_bytes += size(&frame);
        self.keyframes.push_back(Keyframe { frame, grid });
        self.enforce_keyframe_budget();
        true
    }

    /// Keeps the ring within its slot cap and byte budget, evicting the oldest first. The
    /// newest keyframe always stays: a single screen over budget is still the screen on view.
    fn enforce_keyframe_budget(&mut self) {
        while self.keyframes.len() > KEYFRAME_CAP {
            self.drop_oldest_keyframe();
        }
        // The cap bounds memory; the byte budget bounds quality: a high-resolution screen that
        // costs more than its share thins the older ones.
        while self.keyframe_bytes > KEYFRAME_BUDGET && self.keyframes.len() > 1 {
            self.drop_oldest_keyframe();
        }
    }

    fn drop_oldest_keyframe(&mut self) {
        if let Some(gone) = self.keyframes.pop_front() {
            self.keyframe_bytes = self.keyframe_bytes.saturating_sub(keyframe_size(&gone));
        }
    }

    pub(crate) fn clear(&mut self) {
        self.dense.clear();
        self.sparse.frames.clear();
        self.keyframes.clear();
        self.keyframe_bytes = 0;
        // The picture before a clear must not count as a stable sample after it.
        self.keyframe_samples.clear();
    }

    /// Drops every frame of a display that is no longer attached. Its last frame would otherwise
    /// stay newest forever, keep its display label alive and could be sent as an earlier screen.
    pub(crate) fn retain_displays(&mut self, displays: &[u64]) {
        self.dense.retain_displays(displays);
        self.sparse
            .frames
            .retain(|shown| displays.contains(&shown.frame.display));
        self.keyframes
            .retain(|kept| displays.contains(&kept.frame.display));
        self.keyframe_bytes = self.keyframes.iter().map(keyframe_size).sum();
        self.keyframe_samples
            .retain(|display, _| displays.contains(display));
    }
}

#[derive(Debug)]
struct DenseRing {
    keep: Duration,
    frames: VecDeque<Frame>,
    /// Hash of the newest frame of each display, to drop unchanged ones.
    last: HashMap<u64, u64>,
}

impl DenseRing {
    fn new(keep: Duration) -> Self {
        Self {
            keep,
            frames: VecDeque::new(),
            last: HashMap::new(),
        }
    }

    fn push(&mut self, frame: Frame) -> bool {
        let hash = digest(&frame.jpeg);
        if self.last.get(&frame.display) == Some(&hash) {
            // The same screen, but the crop is around the cursor: keep the stored frame (and
            // when it was taken) and move its crop to where the pointer is now. Without this a
            // pointer moved over a static screen would leave the crop where it last changed.
            // A capture without a crop (the cursor read failed) keeps the stored one: the screen
            // is unchanged, so the last crop is still the best there is.
            if let Some((stored, crop)) = self
                .frames
                .iter_mut()
                .rev()
                .find(|stored| stored.display == frame.display)
                .zip(frame.cursor_crop)
            {
                stored.cursor_crop = Some(crop);
            }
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

    /// Drops frames older than the tier's extent, except each display's newest, and returns
    /// those of them tied to one of `moments`, each with when it stopped being on screen.
    fn prune(&mut self, now: SystemTime, moments: &[SystemTime]) -> Vec<(SystemTime, Frame)> {
        let Some(cutoff) = now.checked_sub(self.keep) else {
            return Vec::new();
        };
        let newest = self.newest_per_display();
        let stays = |f: &Frame| f.at >= cutoff || newest.get(&f.display) == Some(&f.at);
        // Only the tied frames are copied; the rest stay in place or are dropped.
        let mut tied = Vec::new();
        for f in &self.frames {
            if stays(f) {
                continue;
            }
            // Not its display's newest, so a later frame of that display exists. Found by time,
            // not position: after a clock step back the deque is not in time order.
            let next = self
                .frames
                .iter()
                .filter(|g| g.display == f.display && g.at > f.at)
                .map(|g| g.at)
                .min()
                .unwrap_or(now);
            if moments.iter().any(|m| f.at <= *m && *m < next) {
                tied.push((next, f.clone()));
            }
        }
        self.frames.retain(|f| stays(f));
        tied
    }

    fn since(&self, cutoff: SystemTime) -> impl Iterator<Item = Frame> + '_ {
        let newest = self.newest_per_display();
        self.frames
            .iter()
            .filter(move |f| f.at >= cutoff || newest.get(&f.display) == Some(&f.at))
            .cloned()
    }

    fn clear(&mut self) {
        self.frames.clear();
        self.last.clear();
    }

    fn retain_displays(&mut self, displays: &[u64]) {
        self.frames
            .retain(|frame| displays.contains(&frame.display));
        self.last.retain(|display, _| displays.contains(display));
    }

    fn bytes(&self) -> usize {
        self.frames.iter().map(size).sum()
    }

    /// The display of the newest frame: the one under the cursor most recently.
    fn main_display(&self) -> Option<u64> {
        self.frames.iter().max_by_key(|f| f.at).map(|f| f.display)
    }

    fn newest_per_display(&self) -> HashMap<u64, SystemTime> {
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

#[derive(Debug)]
struct SparseRing {
    keep: Duration,
    cap: usize,
    /// Oldest first, by when each frame was taken.
    frames: Vec<Shown>,
}

/// A sparse frame and when it stopped being on screen: its display's next frame.
#[derive(Debug)]
struct Shown {
    until: SystemTime,
    frame: Frame,
}

impl SparseRing {
    fn new(keep: Duration, cap: usize) -> Self {
        Self {
            keep,
            cap,
            frames: Vec::new(),
        }
    }

    fn prune(&mut self, now: SystemTime) {
        if let Some(cutoff) = now.checked_sub(self.keep) {
            self.frames.retain(|s| s.until >= cutoff);
        }
    }

    /// Thins the tier until it holds at most `cap` frames in at most `room` bytes.
    fn thin(&mut self, main: Option<u64>, room: usize) {
        let mut bytes: usize = self.frames.iter().map(|s| size(&s.frame)).sum();
        while !self.frames.is_empty() && (self.frames.len() > self.cap || bytes > room) {
            let victim = match self
                .frames
                .iter()
                .position(|s| Some(s.frame.display) != main)
            {
                Some(other) => other,
                None => self.evenly(),
            };
            bytes -= size(&self.frames.remove(victim).frame);
        }
    }

    /// The frame whose removal leaves the smallest gap, the oldest on a tie; never the oldest or
    /// the newest while there are more than two.
    fn evenly(&self) -> usize {
        if self.frames.len() <= 2 {
            return 0;
        }
        (1..self.frames.len() - 1)
            .min_by_key(|&i| {
                self.frames[i + 1]
                    .frame
                    .at
                    .duration_since(self.frames[i - 1].frame.at)
                    .unwrap_or_default()
            })
            .unwrap_or(0)
    }
}

/// The side of the luma grid two captures are compared on: fine enough that a scrolled text or
/// code page moves many cells (its light field averages away at 32×32), coarse enough that a
/// clock digit or a caret moves only a few.
const SCREEN_GRID: u32 = 64;

/// The luminance difference of one grid cell (0..=255 scale) worth counting as changed. Low, so a
/// low-contrast page shift still registers.
const CELL_CHANGE: i16 = 6;

/// The share of grid cells two captures may disagree on and still be one view: one in fifty.
const SAME_SCREEN_SHARE: usize = 50;

/// A luma grid of a capture; `None` when the bytes are not a readable picture.
pub(crate) fn screen_grid(jpeg: &[u8]) -> Option<Vec<u8>> {
    let picture = image::load_from_memory(jpeg).ok()?;
    let small = image::imageops::resize(
        &picture.to_luma8(),
        SCREEN_GRID,
        SCREEN_GRID,
        image::imageops::FilterType::Triangle,
    );
    Some(small.into_raw())
}

/// Whether two grids show the same view, up to the small changes every screen has (a taskbar
/// clock, a blinking caret, a slow animation). A grid that could not be decoded is no evidence of
/// the same view: the capture gets its own slot rather than folding into the old one.
fn same_view(kept: Option<&[u8]>, fresh: Option<&[u8]>) -> bool {
    let (Some(kept), Some(fresh)) = (kept, fresh) else {
        return false;
    };
    let changed = kept
        .iter()
        .zip(fresh)
        .filter(|(kept, fresh)| (i16::from(**kept) - i16::from(**fresh)).abs() > CELL_CHANGE)
        .count();
    changed * SAME_SCREEN_SHARE <= kept.len()
}

/// A kept stable screen, with the grid its similarity was judged on, cached so a later settled
/// change is compared without decoding the stored picture again.
#[derive(Debug)]
struct Keyframe {
    frame: Frame,
    grid: Option<Vec<u8>>,
}

fn keyframe_size(kept: &Keyframe) -> usize {
    size(&kept.frame)
}

fn size(frame: &Frame) -> usize {
    frame.jpeg.len() + frame.cursor_crop.as_ref().map_or(0, |c| c.jpeg.len())
}

fn digest(bytes: &[u8]) -> u64 {
    let mut h = DefaultHasher::new();
    bytes.hash(&mut h);
    h.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use contracts::CursorCrop;

    fn t(secs: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_000 + secs)
    }

    fn frame(at: SystemTime, display: u64, byte: u8) -> Frame {
        Frame {
            at,
            display,
            tier: FrameTier::Dense,
            jpeg: vec![0xFF, 0xD8, byte],
            width: 1512,
            height: 982,
            cursor_crop: None,
        }
    }

    fn frames() -> Frames {
        Frames::new(Duration::from_secs(10), Duration::from_secs(180))
    }

    /// (seconds after t(0), tier) of every frame in the buffer, oldest first.
    fn shape(f: &Frames) -> Vec<(u64, FrameTier)> {
        f.since(SystemTime::UNIX_EPOCH)
            .iter()
            .map(|f| (f.at.duration_since(t(0)).unwrap().as_secs(), f.tier))
            .collect()
    }

    #[test]
    fn unchanged_frames_are_dropped_per_display() {
        let mut ring = DenseRing::new(Duration::from_secs(10));
        assert!(ring.push(frame(t(0), 1, 1)));
        assert!(!ring.push(frame(t(0), 1, 1)), "same picture, same display");
        assert!(ring.push(frame(t(0), 2, 1)), "same picture, other display");
        assert!(ring.push(frame(t(0), 1, 2)));
        assert_eq!(ring.frames.len(), 3);
    }

    #[test]
    fn a_keyframe_of_a_screen_still_open_moves_forward_with_time() {
        let mut f = frames();
        assert!(
            !f.sample_keyframe(frame(t(0), 1, 1), None),
            "one sample is not a stable screen yet"
        );
        assert!(
            f.sample_keyframe(frame(t(1), 1, 1), None),
            "the second identical sample keeps it"
        );
        assert!(
            !f.sample_keyframe(frame(t(2), 1, 1), None),
            "the same screen is kept once"
        );
        let shown = f.since(t(1));
        assert_eq!(shown.len(), 1);
        assert_eq!(
            shown[0].at,
            t(2),
            "a keyframe's moment is when it was last on screen"
        );

        // Still the screen an hour later: refreshed, so a clip still carries it.
        assert!(!f.sample_keyframe(frame(t(3_600), 1, 1), None));
        assert_eq!(
            f.since(t(3_000)).len(),
            1,
            "a screen the user keeps reading does not age out of the clip"
        );
    }

    #[test]
    fn a_keyframe_the_user_left_ages_out_after_the_widest_window() {
        let mut f = frames();
        f.sample_keyframe(frame(t(0), 1, 1), None);
        assert!(f.sample_keyframe(frame(t(1), 1, 1), None));

        // Two hours later, on another screen: the chart from before any clip can reach goes,
        // so its slot can hold a current stable screen.
        f.prune(t(7_200), &[], Some(2));
        assert!(f.since(SystemTime::UNIX_EPOCH).is_empty());
    }

    fn picture(width: u32, height: u32, fill: u8) -> image::GrayImage {
        image::GrayImage::from_pixel(width, height, image::Luma([fill]))
    }

    fn jpeg(picture: &image::GrayImage) -> Vec<u8> {
        jpeg_at(picture, 80)
    }

    fn jpeg_at(picture: &image::GrayImage, quality: u8) -> Vec<u8> {
        let mut bytes = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bytes, quality)
            .encode_image(picture)
            .expect("a test picture encodes");
        bytes
    }

    /// A deterministic field of noise: a picture that costs its JPEG encoder real bytes, so the
    /// keyframe budget can be exercised.
    fn noisy(width: u32, height: u32, seed: u32) -> image::GrayImage {
        let mut state = seed | 1;
        let mut picture = picture(width, height, 0);
        for pixel in picture.iter_mut() {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            *pixel = (state >> 24) as u8;
        }
        picture
    }

    /// A light page of dark text lines, drawn with its first line `shift` pixels below the top.
    fn text_page(shift: i32) -> image::GrayImage {
        let mut page = picture(1280, 720, 235);
        for line in 0..40 {
            let y = 20 + line * 16 - shift;
            if y < 0 {
                continue;
            }
            for x in 100..1100 {
                page.put_pixel(x, y as u32, image::Luma([40]));
            }
        }
        page
    }

    fn keyframe(at: SystemTime, display: u64, jpeg: Vec<u8>) -> Frame {
        Frame {
            at,
            display,
            tier: FrameTier::Keyframe,
            jpeg,
            width: 1512,
            height: 982,
            cursor_crop: None,
        }
    }

    #[test]
    fn a_flickering_screen_updates_its_keyframe_instead_of_crowding_the_ring() {
        let mut f = frames();
        let mut page = picture(320, 200, 200);
        let before = jpeg(&page);
        assert!(!f.sample_keyframe(keyframe(t(0), 1, before.clone()), screen_grid(&before)));
        assert!(f.sample_keyframe(keyframe(t(1), 1, before), None));

        // A taskbar clock ticks: the same view, one small corner changed. Two identical samples
        // make it stable, but it is the same screen, so it must not take a second slot.
        for (x, y) in (0..8).map(|i| (i, i)) {
            page.put_pixel(x, y, image::Luma([0]));
        }
        let ticked = jpeg(&page);
        assert!(!f.sample_keyframe(keyframe(t(2), 1, ticked.clone()), screen_grid(&ticked)));
        assert!(
            !f.sample_keyframe(keyframe(t(3), 1, ticked.clone()), None),
            "the same view is not a new keyframe"
        );
        let kept = f.since(SystemTime::UNIX_EPOCH);
        assert_eq!(kept.len(), 1, "the clock tick did not take a second slot");
        assert_eq!(kept[0].jpeg, ticked, "the keyframe shows the current view");
        assert_eq!(kept[0].at, t(3), "its moment is when it was last on screen");
    }

    #[test]
    fn a_scrolled_page_takes_its_own_keyframe_and_the_earlier_screen_stays() {
        let mut f = frames();
        let mut chart = picture(320, 200, 200);
        for y in 60..120 {
            for x in 40..280 {
                chart.put_pixel(x, y, image::Luma([20]));
            }
        }
        let chart = jpeg(&chart);
        assert!(!f.sample_keyframe(keyframe(t(0), 1, chart.clone()), screen_grid(&chart)));
        assert!(f.sample_keyframe(keyframe(t(1), 1, chart.clone()), None));

        // The user scrolls: the dark band moves to the top and the page below changes.
        let mut scrolled = picture(320, 200, 200);
        for y in 0..40 {
            for x in 0..320 {
                scrolled.put_pixel(x, y, image::Luma([60]));
            }
        }
        let scrolled = jpeg(&scrolled);
        assert!(!f.sample_keyframe(keyframe(t(2), 1, scrolled.clone()), screen_grid(&scrolled)));
        assert!(f.sample_keyframe(keyframe(t(3), 1, scrolled.clone()), None));

        let kept = f.since(SystemTime::UNIX_EPOCH);
        assert_eq!(
            kept.len(),
            2,
            "a different view takes its own slot beside the chart"
        );
        assert_eq!(kept[0].jpeg, chart, "the pre-scroll chart survives");
        assert_eq!(kept[1].jpeg, scrolled, "the new view is the newest");
    }

    #[test]
    fn a_scrolled_text_page_takes_its_own_keyframe_despite_its_light_field() {
        let mut f = frames();
        let page = jpeg(&text_page(0));
        assert!(!f.sample_keyframe(keyframe(t(0), 1, page.clone()), None));
        assert!(f.sample_keyframe(keyframe(t(1), 1, page.clone()), None));

        // The user scrolls a few lines of the same low-contrast page: the layout is unchanged,
        // but the text moved, so this is a different view and both screens must reach the
        // model. A coarse grid averages the light field into one color and would fold it.
        let scrolled = jpeg(&text_page(40));
        assert!(!f.sample_keyframe(keyframe(t(2), 1, scrolled.clone()), None));
        assert!(
            f.sample_keyframe(keyframe(t(3), 1, scrolled.clone()), None),
            "a scroll takes a slot even on a page whose cells are mostly light"
        );
        let kept = f.since(SystemTime::UNIX_EPOCH);
        assert_eq!(kept.len(), 2, "the page before the scroll survives");
        assert_eq!(kept[0].jpeg, page);
        assert_eq!(kept[1].jpeg, scrolled);
    }

    #[test]
    fn returning_to_an_earlier_view_refreshes_its_keyframe_instead_of_duplicating_it() {
        let mut f = frames();
        let chart_picture = |ticked: bool| {
            let mut chart = picture(320, 200, 200);
            for y in 60..120 {
                for x in 40..280 {
                    chart.put_pixel(x, y, image::Luma([20]));
                }
            }
            if ticked {
                for (x, y) in (0..8).map(|i| (i, i)) {
                    chart.put_pixel(x, y, image::Luma([0]));
                }
            }
            chart
        };
        let chart = jpeg(&chart_picture(false));
        assert!(!f.sample_keyframe(keyframe(t(0), 1, chart.clone()), None));
        assert!(f.sample_keyframe(keyframe(t(1), 1, chart.clone()), None));

        // The user scrolls to another page, which takes its own slot.
        let page = jpeg(&picture(320, 200, 60));
        assert!(!f.sample_keyframe(keyframe(t(2), 1, page.clone()), None));
        assert!(f.sample_keyframe(keyframe(t(3), 1, page.clone()), None));
        assert_eq!(f.since(SystemTime::UNIX_EPOCH).len(), 2);

        // They scroll back to the chart; the taskbar clock ticked meanwhile, so the bytes differ
        // from the chart's held keyframe. The view is still the chart, so it refreshes that
        // slot; comparing only with the newest keyframe (the page) would store the chart twice.
        let back = jpeg(&chart_picture(true));
        assert!(!f.sample_keyframe(keyframe(t(4), 1, back.clone()), None));
        assert!(
            !f.sample_keyframe(keyframe(t(5), 1, back.clone()), None),
            "a view the ring already holds does not take a second slot"
        );
        let kept = f.since(SystemTime::UNIX_EPOCH);
        assert_eq!(kept.len(), 2, "no duplicate of the chart");
        assert_eq!(kept[0].jpeg, page, "the intermediate page survives");
        assert_eq!(kept[1].jpeg, back, "the chart's keyframe shows the tick");
        assert_eq!(kept[1].at, t(5), "and it is the screen the user is on");
    }

    #[test]
    fn an_in_place_update_still_honours_the_keyframe_budget() {
        let mut f = frames();
        // A plain screen from an earlier window, and a noisy one that settles after it.
        let plain = jpeg(&picture(320, 200, 200));
        f.sample_keyframe(keyframe(t(0), 1, plain.clone()), None);
        assert!(f.sample_keyframe(keyframe(t(1), 1, plain), None));
        let noisy_view = noisy(256, 256, 7);
        let settled = jpeg(&noisy_view);
        assert!(!f.sample_keyframe(keyframe(t(0), 2, settled.clone()), None));
        assert!(f.sample_keyframe(keyframe(t(1), 2, settled.clone()), None));
        assert_eq!(f.keyframes.len(), 2);
        // Four real captures can fill the budget exactly; that is the state this exercises.
        f.keyframe_bytes = KEYFRAME_BUDGET;

        // The same noisy view re-encoded at a higher quality: still one view, but a larger
        // picture. Updating the slot in place must re-run the eviction, not leave the ring over
        // its budget until some later push.
        let bigger = jpeg_at(&noisy_view, 100);
        assert!(
            bigger.len() > settled.len(),
            "the higher-quality encode is the larger picture"
        );
        assert!(!f.sample_keyframe(keyframe(t(2), 2, bigger.clone()), None));
        assert!(!f.sample_keyframe(keyframe(t(3), 2, bigger.clone()), None));

        assert_eq!(
            f.keyframes.back().map(|kept| kept.frame.jpeg.clone()),
            Some(bigger),
            "the current view is the one that stays"
        );
        assert!(
            f.keyframe_bytes <= KEYFRAME_BUDGET || f.keyframes.len() == 1,
            "an in-place update is evicted down to the budget, or to the one screen on view"
        );
    }

    #[test]
    fn only_a_settled_change_that_is_not_already_held_is_worth_comparing() {
        let mut f = frames();
        let chart = jpeg(&picture(320, 200, 200));
        assert!(
            !f.sample_settles(1, &chart),
            "the first sample has nothing to compare against"
        );
        f.sample_keyframe(keyframe(t(0), 1, chart.clone()), None);
        assert!(
            f.sample_settles(1, &chart),
            "the second identical sample is the moment to compare"
        );
        f.sample_keyframe(keyframe(t(1), 1, chart.clone()), None);
        assert!(
            !f.sample_settles(1, &chart),
            "the held picture itself needs no comparison"
        );
        let other = jpeg(&picture(320, 200, 60));
        assert!(
            !f.sample_settles(1, &other),
            "a new picture is not a settled change yet"
        );
        f.sample_keyframe(keyframe(t(2), 1, other.clone()), None);
        assert!(
            f.sample_settles(1, &other),
            "a settled change is compared with the display's newest keyframe"
        );
    }

    #[test]
    fn an_unchanged_screen_takes_the_new_crop() {
        let mut ring = DenseRing::new(Duration::from_secs(10));
        let mut first = frame(t(0), 1, 1);
        first.cursor_crop = Some(CursorCrop {
            jpeg: vec![0xFF, 0xD8, 1],
            region: (0.1, 0.1, 0.25, 0.25),
        });
        assert!(ring.push(first));

        // The pointer moved, the screen did not.
        let mut second = frame(t(1), 1, 1);
        second.cursor_crop = Some(CursorCrop {
            jpeg: vec![0xFF, 0xD8, 2],
            region: (0.6, 0.6, 0.25, 0.25),
        });
        assert!(!ring.push(second), "the screen did not change");
        assert_eq!(ring.frames.len(), 1, "the stored frame stays");
        assert_eq!(
            ring.frames[0].cursor_crop.as_ref().map(|c| c.region),
            Some((0.6, 0.6, 0.25, 0.25)),
            "the crop follows the cursor"
        );
        assert_eq!(ring.frames[0].at, t(0), "the screen was taken at t(0)");

        // A capture whose cursor read failed carries no crop; the stored one stays.
        assert!(!ring.push(frame(t(2), 1, 1)));
        assert_eq!(
            ring.frames[0].cursor_crop.as_ref().map(|c| c.region),
            Some((0.6, 0.6, 0.25, 0.25)),
            "a tick without a crop does not erase the last one"
        );
    }

    #[test]
    fn old_untied_frames_go_but_the_newest_of_each_display_stays() {
        let mut f = frames();
        f.push(frame(t(0), 1, 1));
        f.push(frame(t(1), 1, 2));
        f.push(frame(t(12), 1, 3));
        f.prune(t(13), &[], None);
        assert_eq!(
            shape(&f),
            [(12, FrameTier::Dense)],
            "no event, no sparse frame"
        );

        // A static screen: nothing new for a minute, the last frame is still there.
        f.prune(t(80), &[], None);
        let kept = f.since(t(75));
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].jpeg[2], 3);
    }

    #[test]
    fn a_tied_frame_ages_into_the_sparse_tier() {
        // Preview from 0 s, a switch to TextEdit at 3 s, TextEdit's frame at 3.5 s.
        let mut f = frames();
        f.push(frame(t(0), 1, 1));
        f.push(frame(t(1), 1, 2));
        f.push(frame(t(3) + Duration::from_millis(500), 1, 3));
        let switch = t(3);
        f.prune(t(18), &[switch], None);
        assert_eq!(
            shape(&f),
            [(1, FrameTier::Sparse), (3, FrameTier::Dense)],
            "the newest frame before the switch is kept, the one before it is not"
        );
        assert_eq!(f.since(t(0))[0].jpeg[2], 2);

        // It stays for 3 min after it was left (3.5 s, when TextEdit's frame came), then goes.
        f.prune(t(183), &[switch], None);
        assert_eq!(shape(&f).len(), 2);
        f.prune(t(184), &[switch], None);
        assert_eq!(shape(&f), [(3, FrameTier::Dense)]);
    }

    #[test]
    fn a_screen_left_after_a_long_dwell_counts_from_when_it_was_left() {
        // Preview unchanged for 4 min (one frame), then a switch to TextEdit.
        let mut f = frames();
        f.push(frame(t(0), 1, 1));
        f.prune(t(239), &[], None);
        f.push(frame(t(241), 1, 2));
        f.prune(t(260), &[t(240)], None);
        assert_eq!(
            shape(&f),
            [(0, FrameTier::Sparse), (241, FrameTier::Dense)],
            "taken 4 min ago, but left 19 s ago"
        );
        assert_eq!(f.since(t(200)).len(), 2, "on screen inside the window");
        assert_eq!(f.since(t(245)).len(), 1, "left before the window");

        // It goes 3 min after it was left, not after it was taken.
        f.prune(t(421), &[t(240)], None);
        assert_eq!(shape(&f).len(), 2);
        f.prune(t(422), &[t(240)], None);
        assert_eq!(shape(&f), [(241, FrameTier::Dense)]);
    }

    #[test]
    fn a_moment_after_the_next_frame_ties_that_frame_instead() {
        let mut f = frames();
        f.push(frame(t(0), 1, 1));
        f.push(frame(t(2), 1, 2));
        f.push(frame(t(4), 1, 3));
        // A click exactly when the second frame was taken: the screen then is that frame.
        f.prune(t(20), &[t(2)], None);
        assert_eq!(shape(&f), [(2, FrameTier::Sparse), (4, FrameTier::Dense)]);
    }

    #[test]
    fn the_snapshot_window_bounds_the_sparse_tier() {
        let mut f = frames();
        f.push(frame(t(0), 1, 1));
        f.push(frame(t(50), 1, 2));
        f.push(frame(t(100), 1, 3));
        f.prune(t(120), &[t(1), t(51)], None);
        // The frame taken at 0 s was on screen until 50 s.
        assert_eq!(f.since(t(40)).len(), 3, "on screen inside the window");
        assert_eq!(
            f.since(t(60)).len(),
            2,
            "the frame at 0 s was left before the window"
        );
    }

    #[test]
    fn the_cursor_display_survives_thinning_when_another_display_is_newest() {
        let mut f = frames();
        f.sparse.cap = 2;
        f.sparse.frames.push(Shown {
            until: t(10),
            frame: frame(t(1), 1, 1),
        });
        f.sparse.frames.push(Shown {
            until: t(2),
            frame: frame(t(2), 2, 2),
        });
        f.sparse.frames.push(Shown {
            until: t(3),
            frame: frame(t(3), 2, 3),
        });
        // Display 2 has the newest frame, but the cursor is on display 1: thin removes display
        // 2's older frame, not the cursor display's earlier screen.
        f.sparse.thin(Some(1), usize::MAX);
        assert_eq!(f.sparse.frames.len(), 2);
        assert!(
            f.sparse.frames.iter().any(|s| s.frame.display == 1),
            "the cursor display's frame survives"
        );
        assert_eq!(f.sparse.frames.last().unwrap().frame.at, t(3));
    }

    #[test]
    fn the_cap_thins_other_displays_first_then_evenly() {
        let mut f = frames();
        f.sparse.cap = 4;
        // Display 2 got one frame early on; display 1 a frame every second.
        f.push(frame(t(0), 2, 0));
        for i in 0..8u64 {
            f.push(frame(t(1 + i), 1, i as u8 + 1));
        }
        f.push(frame(t(30), 2, 9));
        f.push(frame(t(40), 1, 99));
        // Every frame is tied.
        let moments: Vec<SystemTime> = (0..10).map(|i| t(i) + Duration::from_millis(500)).collect();
        f.prune(t(45), &moments, None);
        // Display 1 is the main one (it has the newest frame): display 2's old frame went first,
        // then display 1's evenly, keeping the oldest and the newest.
        let sparse: Vec<u64> = shape(&f)
            .into_iter()
            .filter(|(_, tier)| *tier == FrameTier::Sparse)
            .map(|(at, _)| at)
            .collect();
        assert_eq!(
            sparse,
            [1, 3, 5, 8],
            "the span 1..8 s survives at a lower density"
        );
        assert!(
            f.since(t(0))
                .iter()
                .any(|fr| fr.display == 2 && fr.at == t(30)),
            "display 2's newest frame is still kept"
        );
    }

    #[test]
    fn the_byte_budget_thins_the_sparse_tier() {
        let mut f = frames();
        let big = |at, byte| Frame {
            jpeg: vec![byte; 100],
            ..frame(at, 1, byte)
        };
        for i in 0..6u64 {
            f.push(big(t(i), i as u8));
        }
        f.push(big(t(30), 50));
        f.budget = 450; // the dense frame (100 bytes) and three sparse ones
        let moments: Vec<SystemTime> = (0..6).map(t).collect();
        f.prune(t(35), &moments, None);
        let shape = shape(&f);
        assert_eq!(shape.len(), 4, "{shape:?}");
        assert_eq!(shape[0].0, 0, "the oldest stays");
        assert_eq!(shape[3], (30, FrameTier::Dense));
    }

    #[test]
    fn the_sparse_tier_stays_oldest_first_across_displays() {
        // Display 2's frame stays dense as its newest while display 1's frames age into the
        // sparse tier; once replaced, it must go in before them, not after.
        let mut f = frames();
        f.push(frame(t(0), 2, 0));
        f.push(frame(t(1), 1, 1));
        f.push(frame(t(2), 1, 2));
        f.prune(t(20), &[t(0), t(1)], None);
        f.push(frame(t(25), 2, 9));
        f.prune(t(40), &[t(0), t(1)], None);
        let sparse: Vec<(u64, u64)> = f
            .sparse
            .frames
            .iter()
            .map(|s| {
                (
                    s.frame.at.duration_since(t(0)).unwrap().as_secs(),
                    s.frame.display,
                )
            })
            .collect();
        assert_eq!(sparse, [(0, 2), (1, 1)]);

        // Thinning then drops the oldest other-display frame, whatever order frames came in.
        f.push(frame(t(41), 2, 10));
        f.push(frame(t(42), 1, 3));
        f.sparse.cap = 1;
        f.prune(t(43), &[], None);
        assert_eq!(f.sparse.frames.len(), 1);
        assert_eq!(f.sparse.frames[0].frame.display, 1);
    }

    #[test]
    fn a_clock_step_back_does_not_mis_tie_frames() {
        // Pushed in this order after the clock stepped back: 10 s, then 5 s, then 20 s.
        let mut ring = DenseRing::new(Duration::from_secs(10));
        ring.push(frame(t(10), 1, 1));
        ring.push(frame(t(5), 1, 2));
        ring.push(frame(t(20), 1, 3));
        // A click at 12 s shows the 10 s frame: the next frame in time is the 20 s one, not
        // the 5 s one pushed after it.
        let tied = ring.prune(t(40), &[t(12)]);
        assert_eq!(tied.len(), 1);
        assert_eq!((tied[0].0, tied[0].1.at), (t(20), t(10)));
    }

    #[test]
    fn the_ring_is_capped_even_when_pruning_cannot_run() {
        // The clock stepped back: every frame looks newer than `now`, so prune keeps them all.
        let mut ring = DenseRing::new(Duration::from_secs(10));
        ring.push(frame(t(0), 2, 0));
        for i in 0..200u64 {
            ring.push(frame(t(i), 1, (i % 2) as u8 + 1));
        }
        assert!(ring.prune(SystemTime::UNIX_EPOCH, &[]).is_empty());
        assert_eq!(ring.frames.len(), MAX_FRAMES);
        assert_eq!(ring.frames.back().unwrap().at, t(199));
        // Display 2's only frame went: its picture counts as new again.
        assert!(ring.push(frame(t(0), 2, 0)));
    }

    #[test]
    fn an_unplugged_display_is_evicted() {
        let mut f = frames();
        f.push(frame(t(0), 1, 1));
        f.push(frame(t(1), 2, 2));
        f.retain_displays(&[1]);
        assert!(
            f.since(SystemTime::UNIX_EPOCH)
                .iter()
                .all(|fr| fr.display == 1)
        );
        assert!(
            f.push(frame(t(2), 2, 2)),
            "the display is new again after replugging"
        );
    }

    #[test]
    fn clear_empties_both_tiers_and_forgets_the_last_picture() {
        let mut f = frames();
        f.push(frame(t(0), 1, 1));
        f.push(frame(t(5), 1, 2));
        f.prune(t(20), &[t(1)], None);
        assert_eq!(shape(&f).len(), 2);
        f.clear();
        assert!(shape(&f).is_empty());
        assert!(
            f.push(frame(t(21), 1, 2)),
            "after a pause the same picture counts again"
        );
    }
}
