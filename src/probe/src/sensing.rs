//! The sensing seam (#305, #297 §6): one place owns the order the ask depends on — the Recorder
//! snapshot first, then the context packet, then the clip's attention facts.
//!
//! Callers depend on [`SensePort`], never on how the sensors are reached. [`LocalSense`] runs
//! them in this process today; S7's `ProbeSense` answers the same call from the resident Probe
//! over the loopback link, so the caller learns neither the process boundary nor the fallback.
//! The port adds no OS call of its own: driver reads stay in `protocols` and the recorder stays
//! a caller-supplied snapshot.

use contracts::{AttentionClip, ContextPacket};
use driver::OsDriver;

use crate::attention_packet::attach_attention;

/// One look's sensors, behind one seam (#297 §6). Whichever side of a process boundary answers,
/// the order is the same: snapshot, capture, attach.
pub trait SensePort {
    /// Snapshot, capture and attach in the order the ask depends on. `snapshot` must run
    /// first — the recent-activity buffer is a copy of memory taken before the driver reads, so
    /// a capture that takes time cannot push an event out of the clip — and it runs once.
    /// `trace` is called before each step.
    fn capture_scene(
        &self,
        snapshot: &mut dyn FnMut() -> Option<AttentionClip>,
        trace: &mut dyn FnMut(&'static str),
    ) -> (ContextPacket, Option<AttentionClip>);
}

/// The in-process sensors: today's implementation, behind [`SensePort`].
pub struct LocalSense<'a> {
    driver: &'a dyn OsDriver,
}

impl<'a> LocalSense<'a> {
    pub fn new(driver: &'a dyn OsDriver) -> Self {
        Self { driver }
    }
}

impl SensePort for LocalSense<'_> {
    fn capture_scene(
        &self,
        snapshot: &mut dyn FnMut() -> Option<AttentionClip>,
        trace: &mut dyn FnMut(&'static str),
    ) -> (ContextPacket, Option<AttentionClip>) {
        trace("snapshot");
        let clip = snapshot();
        let mut packet = protocols::api::capture_context_traced(self.driver, trace);
        if let Some(clip) = &clip {
            trace("attach_attention");
            attach_attention(&mut packet, clip);
        }
        (packet, clip)
    }
}

/// [`SensePort::capture_scene`] with no tracing, kept as the plain entry.
pub fn capture_scene(
    driver: &dyn OsDriver,
    snapshot: impl FnOnce() -> Option<AttentionClip>,
) -> (ContextPacket, Option<AttentionClip>) {
    capture_scene_traced(driver, snapshot, &mut |_| {})
}

/// [`capture_scene`], reporting each step to `trace` *before* it runs. A native crash inside one
/// driver call cannot be reported as a note, so a caller that prints the step first leaves the
/// last line naming where a running process died (#149).
pub fn capture_scene_traced(
    driver: &dyn OsDriver,
    snapshot: impl FnOnce() -> Option<AttentionClip>,
    trace: &mut dyn FnMut(&'static str),
) -> (ContextPacket, Option<AttentionClip>) {
    let mut snapshot = Some(snapshot);
    LocalSense::new(driver).capture_scene(&mut || snapshot.take().and_then(|taken| taken()), trace)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, SystemTime};

    use contracts::{AttentionEvent, AttentionEventKind};
    use driver::{
        CursorPosition, DisplayId, DriverError, FocusedApp, HotKey, HotKeyCallback, HotKeyId,
        InputAction, Permission, PermissionStatus, Platform, Result, Screenshot, ScreenshotRequest,
        UiNode, UiTreeRequest,
    };

    use super::*;

    /// Records the order the shared capture steps run in.
    struct FakeDriver {
        order: Arc<Mutex<Vec<&'static str>>>,
        focus_reads: AtomicUsize,
    }

    impl FakeDriver {
        fn new(order: Arc<Mutex<Vec<&'static str>>>) -> Self {
            Self {
                order,
                focus_reads: AtomicUsize::new(0),
            }
        }

        fn note(&self, step: &'static str) {
            self.order.lock().unwrap().push(step);
        }
    }

    impl OsDriver for FakeDriver {
        fn platform(&self) -> Platform {
            Platform::Windows
        }
        fn permissions(&self) -> Vec<PermissionStatus> {
            vec![]
        }
        fn request_permission(&self, _: Permission) -> Result<()> {
            Ok(())
        }
        fn focused_app(&self) -> Result<FocusedApp> {
            self.focus_reads.fetch_add(1, Ordering::SeqCst);
            self.note("capture");
            Ok(FocusedApp {
                // No stable id: the default policy excludes every app, so the capture stays
                // deterministic and the attention facts are the only thing asserted.
                name: None,
                id: None,
                pid: None,
                window_title: None,
                document_path: None,
                display: None,
                window: None,
            })
        }
        fn selected_text(&self, _: Option<&FocusedApp>) -> Result<Option<String>> {
            Ok(None)
        }
        fn browser_url(&self, _: &FocusedApp) -> Result<Option<String>> {
            Ok(None)
        }
        fn cursor(&self) -> Result<CursorPosition> {
            Ok(CursorPosition {
                display: DisplayId(1),
                x: 0.0,
                y: 0.0,
            })
        }
        fn screenshot(&self, _: &ScreenshotRequest) -> Result<Screenshot> {
            Err(DriverError::unsupported("screenshot", Platform::Windows))
        }
        fn ui_tree(&self, _: &UiTreeRequest) -> Result<UiNode> {
            Err(DriverError::unsupported("ui_tree", Platform::Windows))
        }
        fn perform(&self, _: &InputAction) -> Result<()> {
            Ok(())
        }
        fn register_hotkey(&self, _: HotKey, _: HotKeyCallback) -> Result<HotKeyId> {
            Ok(HotKeyId(1))
        }
        fn unregister_hotkey(&self, _: HotKeyId) -> Result<()> {
            Ok(())
        }
        fn secret_get(&self, _: &str) -> Result<Option<String>> {
            Ok(None)
        }
        fn secret_set(&self, _: &str, _: &str) -> Result<()> {
            Ok(())
        }
        fn secret_delete(&self, _: &str) -> Result<()> {
            Ok(())
        }
    }

    fn at(secs: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_000 + secs)
    }

    fn clip() -> AttentionClip {
        AttentionClip {
            hotkey_at: Some(at(10)),
            events: vec![AttentionEvent {
                at: at(8),
                kind: AttentionEventKind::FocusChanged {
                    display: None,
                    display_since: Some(at(8)),
                    app: Some("Xcode".into()),
                    window_title: Some("main.rs".into()),
                },
            }],
            ..Default::default()
        }
    }

    #[test]
    fn the_snapshot_is_taken_before_the_capture_reads() {
        let order = Arc::new(Mutex::new(Vec::new()));
        let driver = FakeDriver::new(Arc::clone(&order));
        let taken = order.clone();
        let (_, returned) = capture_scene(&driver, || {
            taken.lock().unwrap().push("snapshot");
            Some(clip())
        });
        assert_eq!(
            order.lock().unwrap().as_slice(),
            ["snapshot", "capture"],
            "the clip is a copy of memory taken before the driver reads"
        );
        assert!(returned.is_some());
    }

    #[test]
    fn the_traced_entry_reports_the_snapshot_step_first() {
        let order = Arc::new(Mutex::new(Vec::new()));
        let driver = FakeDriver::new(order.clone());
        let mut steps = Vec::new();
        let (_, returned) = capture_scene_traced(
            &driver,
            || {
                order.lock().unwrap().push("snapshot");
                Some(clip())
            },
            &mut |step| steps.push(step),
        );
        assert_eq!(
            steps.first().copied(),
            Some("snapshot"),
            "a crash inside the snapshot names that step, not the one before it (#149): {steps:?}"
        );
        assert!(steps.contains(&"attach_attention"), "{steps:?}");
        assert!(returned.is_some());
    }

    #[test]
    fn the_returned_packet_carries_the_clips_attention_facts() {
        let order = Arc::new(Mutex::new(Vec::new()));
        let driver = FakeDriver::new(order);
        let (packet, clip) = capture_scene(&driver, || Some(clip()));
        assert!(clip.is_some());
        assert_eq!(
            packet.recent_activity.as_deref(),
            Some("2.0 s ago: switched to Xcode — \"main.rs\"")
        );
    }

    #[test]
    fn no_clip_leaves_the_attention_fields_empty() {
        let order = Arc::new(Mutex::new(Vec::new()));
        let driver = FakeDriver::new(order);
        let (packet, clip) = capture_scene(&driver, || None);
        assert!(clip.is_none());
        assert_eq!(packet.recent_activity, None);
        assert!(packet.earlier_frames.is_empty());
    }

    #[test]
    fn the_local_sense_port_takes_the_same_steps_as_the_free_entry() {
        let order = Arc::new(Mutex::new(Vec::new()));
        let driver = FakeDriver::new(order.clone());
        let taken = order.clone();
        let mut steps = Vec::new();
        let (packet, clip) = LocalSense::new(&driver).capture_scene(
            &mut || {
                taken.lock().unwrap().push("snapshot");
                Some(clip())
            },
            &mut |step| steps.push(step),
        );
        assert_eq!(
            order.lock().unwrap().as_slice(),
            ["snapshot", "capture"],
            "the port owns the same order as the free entry"
        );
        assert_eq!(steps.first().copied(), Some("snapshot"));
        assert!(steps.contains(&"attach_attention"), "{steps:?}");
        assert_eq!(
            packet.recent_activity.as_deref(),
            Some("2.0 s ago: switched to Xcode — \"main.rs\"")
        );
        assert!(clip.is_some());
    }

    #[test]
    fn a_look_runs_the_snapshot_exactly_once() {
        let order = Arc::new(Mutex::new(Vec::new()));
        let driver = FakeDriver::new(order);
        let runs = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&runs);
        LocalSense::new(&driver).capture_scene(
            &mut || {
                counted.fetch_add(1, Ordering::SeqCst);
                Some(clip())
            },
            &mut |_| {},
        );
        assert_eq!(runs.load(Ordering::SeqCst), 1, "one copy per look");
    }
}
