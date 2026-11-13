//! The composition root's media wiring: the L1 `MediaManager` behind the Probe's `MediaPort`.
//! This is the only place the runtime names the concrete store (#243); the Probe keeps seeing
//! just the port. Every put stays in memory (Invariants 4 & 6).

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

use contracts::{
    Issue, IssueKind, LeaseId, MediaId, MediaKind, MediaLocation, MediaRef, TtlPolicy,
};
use media_manager::api::{EphemeralEviction, EphemeralPriority, EphemeralPutOptions, MediaManager};
use probe::api::{CapturePolicy, MediaPort, MediaPriority, MediaPutPolicy, MediaRead};

/// The shared media manager as the Probe's media port. The caller configures the manager's
/// budget and base before wrapping it; the port can only add items, never choose the budget.
pub fn media_port(manager: Arc<Mutex<MediaManager>>) -> Arc<dyn MediaPort> {
    Arc::new(MediaManagerPort { manager })
}

struct MediaManagerPort {
    manager: Arc<Mutex<MediaManager>>,
}

impl MediaManagerPort {
    /// Locks the manager, ignoring poisoning: the store stays usable after a panicked caller.
    fn lock(&self) -> MutexGuard<'_, MediaManager> {
        self.manager
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl MediaPort for MediaManagerPort {
    fn put_ephemeral(
        &self,
        kind: MediaKind,
        bytes: &[u8],
        ttl: Duration,
        capture: &CapturePolicy<'_>,
    ) -> (MediaRef, Vec<Issue>) {
        // The historical method has no clock of its own; the store and the TTL share this one.
        let now = SystemTime::now();
        let ttl = TtlPolicy {
            created_at: now,
            duration: ttl,
        };
        let mut manager = self.lock();
        // Refuse before the sweep and the put, so a paused or denied capture has no side effect.
        if let Some(issue) = manager.capture_refusal(capture, &format!("ephemeral {kind:?} media"))
        {
            return (refused(kind, now), vec![issue]);
        }
        // Sweep like the old in-memory store did, but only the memory half: this path must never
        // open the artifact database or touch `base/media`.
        manager.gc_ephemeral(now);
        let (media, issues) = manager.put_ephemeral(kind, bytes, ttl, None, capture);
        (media.unwrap_or_else(|| refused(kind, now)), issues)
    }

    fn put_ephemeral_with(
        &self,
        kind: MediaKind,
        bytes: &[u8],
        ttl: Duration,
        now: SystemTime,
        policy: MediaPutPolicy,
        capture: &CapturePolicy<'_>,
    ) -> (MediaRef, Vec<Issue>) {
        let ttl = TtlPolicy {
            created_at: now,
            duration: ttl,
        };
        // One lock scope for the sweep and the put, so concurrent captures cannot interleave
        // them. The policy opts into budget eviction; the budget itself stays with the manager.
        let mut manager = self.lock();
        // Refuse before the sweep and the put, so a paused or denied capture has no side effect.
        if let Some(issue) = manager.capture_refusal(capture, &format!("ephemeral {kind:?} media"))
        {
            return (refused(kind, now), vec![issue]);
        }
        manager.gc_ephemeral(now);
        let report = manager.put_ephemeral_with(
            kind,
            bytes,
            ttl,
            now,
            EphemeralPutOptions {
                budget_bytes: None,
                eviction: EphemeralEviction::Evict,
                display: policy.display,
                priority: match policy.priority {
                    MediaPriority::InactiveDisplay => EphemeralPriority::InactiveDisplay,
                    MediaPriority::Normal => EphemeralPriority::Normal,
                    MediaPriority::Pinned => EphemeralPriority::Pinned,
                },
            },
            capture,
        );
        let mut issues = report.issues;
        issues.extend(report.evicted.iter().map(|id| {
            Issue::new(
                IssueKind::OverBudget,
                format!("evicted media {id} to stay within the ephemeral byte cap"),
            )
        }));
        (report.media.unwrap_or_else(|| refused(kind, now)), issues)
    }

    fn read_ephemeral(
        &self,
        id: &MediaId,
        offset: u64,
        max_bytes: usize,
        now: SystemTime,
    ) -> (Option<MediaRead>, Vec<Issue>) {
        let mut manager = self.lock();
        // Expiry is enforced on the read path too: a fetch after the TTL reports `Expired` rather
        // than resurrecting data, and the memory-only sweep never touches the artifact store.
        manager.gc_ephemeral(now);
        let Some(bytes) = manager.get_ephemeral(id) else {
            return (
                None,
                vec![Issue::new(
                    IssueKind::Expired,
                    format!("ephemeral media {id} is no longer held"),
                )],
            );
        };
        let total_len = bytes.len() as u64;
        let Ok(start) = usize::try_from(offset) else {
            return (None, vec![offset_issue(offset, total_len)]);
        };
        if start > bytes.len() {
            return (None, vec![offset_issue(offset, total_len)]);
        }
        let end = start.saturating_add(max_bytes).min(bytes.len());
        (
            Some(MediaRead {
                bytes: bytes[start..end].to_vec(),
                total_len,
            }),
            Vec::new(),
        )
    }

    fn lease_ephemeral(
        &self,
        id: &MediaId,
        now: SystemTime,
        ttl: Duration,
    ) -> (Option<LeaseId>, Vec<Issue>) {
        let mut manager = self.lock();
        manager.gc_ephemeral(now);
        manager.acquire(id, now, ttl)
    }

    fn release_ephemeral(&self, lease: &LeaseId) -> Vec<Issue> {
        self.lock().release(lease)
    }
}

fn offset_issue(offset: u64, total_len: u64) -> Issue {
    Issue::new(
        IssueKind::Failed,
        format!("media offset {offset} is beyond the {total_len} byte item"),
    )
}

/// The refusal shape the port promises: empty id, no TTL, no bytes.
fn refused(kind: MediaKind, now: SystemTime) -> MediaRef {
    MediaRef {
        id: String::new(),
        kind,
        location: MediaLocation::Memory,
        ttl: None,
        size_bytes: 0,
        created_at: now,
        issues: vec![],
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    static NEXT: AtomicU64 = AtomicU64::new(0);

    const T0: SystemTime = SystemTime::UNIX_EPOCH;

    fn temp_base(tag: &str) -> PathBuf {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "tweakie-media-port-{tag}-{}-{id}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn manager_with(base: &Path, budget: u64) -> Arc<Mutex<MediaManager>> {
        Arc::new(Mutex::new(
            MediaManager::new(base).with_ephemeral_budget(budget),
        ))
    }

    fn stored(manager: &Arc<Mutex<MediaManager>>, id: &str) -> bool {
        manager
            .lock()
            .unwrap()
            .get_ephemeral(&id.to_owned())
            .is_some()
    }

    fn base_of(manager: &Arc<Mutex<MediaManager>>) -> PathBuf {
        manager
            .lock()
            .unwrap()
            .artifact_root()
            .parent()
            .expect("the artifact root is below the base")
            .to_path_buf()
    }

    #[test]
    fn refuse_only_puts_keep_the_historical_behavior() {
        let dir = temp_base("refuse");
        let manager = manager_with(&dir, 10);
        let port = media_port(manager.clone());

        let (first, issues) = port.put_ephemeral(
            MediaKind::Screenshot,
            &[1; 10],
            Duration::from_secs(60),
            &CapturePolicy::default(),
        );
        assert!(issues.is_empty(), "{issues:?}");
        assert!(!first.id.is_empty());

        let (refused, issues) = port.put_ephemeral(
            MediaKind::Screenshot,
            &[2; 1],
            Duration::from_secs(60),
            &CapturePolicy::default(),
        );
        assert!(refused.id.is_empty(), "a refused put returns an empty id");
        assert!(refused.ttl.is_none());
        assert_eq!(refused.size_bytes, 0);
        assert_eq!(refused.location, MediaLocation::Memory);
        assert!(
            issues
                .iter()
                .any(|issue| issue.kind == IssueKind::OverBudget)
        );
        assert!(stored(&manager, &first.id), "nothing was evicted");

        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_paused_or_denied_capture_is_refused_before_the_sweep_and_the_put() {
        let dir = temp_base("privacy-gate");
        let manager = manager_with(&dir, 128);
        let port = media_port(manager.clone());
        let (first, _) = port.put_ephemeral(
            MediaKind::Screenshot,
            &[1; 10],
            Duration::from_secs(60),
            &CapturePolicy::default(),
        );
        assert!(stored(&manager, &first.id));
        let denied = ["BankApp".to_owned()];

        for policy in [
            CapturePolicy {
                paused: true,
                ..CapturePolicy::default()
            },
            CapturePolicy {
                denied_apps: &denied,
                frontmost_app: Some("BankApp"),
                ..CapturePolicy::default()
            },
            CapturePolicy {
                denied_apps: &denied,
                frontmost_app: None,
                ..CapturePolicy::default()
            },
        ] {
            let (refused, issues) = port.put_ephemeral_with(
                MediaKind::Screenshot,
                &[2; 10],
                Duration::from_secs(60),
                T0,
                MediaPutPolicy::default(),
                &policy,
            );
            assert!(refused.id.is_empty());
            assert_eq!(issues.len(), 1);
            assert_eq!(issues[0].kind, IssueKind::PermissionDenied);
        }

        assert!(
            stored(&manager, &first.id),
            "a refused put has no side effect on the store"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn an_expired_item_is_swept_on_the_next_put() {
        let dir = temp_base("expiry");
        let manager = manager_with(&dir, 1_000);
        let port = media_port(manager.clone());

        let (first, _) = port.put_ephemeral_with(
            MediaKind::Frame,
            &[1; 10],
            Duration::ZERO,
            T0,
            MediaPutPolicy::default(),
            &CapturePolicy::default(),
        );
        let (second, issues) = port.put_ephemeral_with(
            MediaKind::Frame,
            &[2; 10],
            Duration::from_secs(60),
            T0,
            MediaPutPolicy::default(),
            &CapturePolicy::default(),
        );

        assert!(!first.id.is_empty() && !second.id.is_empty());
        assert!(issues.is_empty(), "TTL expiry is silent: {issues:?}");
        assert!(!stored(&manager, &first.id), "the expired item is swept");
        assert!(stored(&manager, &second.id));

        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn an_inactive_displays_item_is_evicted_before_an_older_normal_item() {
        let dir = temp_base("priority");
        let manager = manager_with(&dir, 20);
        let port = media_port(manager.clone());
        let ttl = Duration::from_secs(60);
        // Crops are not frames, so newest-frame protection cannot mask the priority order.
        let normal = port
            .put_ephemeral_with(
                MediaKind::CursorCrop,
                &[1; 10],
                ttl,
                T0,
                MediaPutPolicy {
                    display: Some(1),
                    priority: MediaPriority::Normal,
                },
                &CapturePolicy::default(),
            )
            .0;
        let inactive = port
            .put_ephemeral_with(
                MediaKind::CursorCrop,
                &[2; 10],
                ttl,
                T0,
                MediaPutPolicy {
                    display: Some(2),
                    priority: MediaPriority::InactiveDisplay,
                },
                &CapturePolicy::default(),
            )
            .0;

        let (_, issues) = port.put_ephemeral_with(
            MediaKind::CursorCrop,
            &[3; 10],
            ttl,
            T0,
            MediaPutPolicy {
                display: Some(3),
                priority: MediaPriority::Normal,
            },
            &CapturePolicy::default(),
        );

        assert!(!normal.id.is_empty() && !inactive.id.is_empty());
        assert!(
            !stored(&manager, &inactive.id),
            "the inactive display is reclaimed first"
        );
        assert!(
            stored(&manager, &normal.id),
            "the older normal item survives"
        );
        assert!(issues.iter().any(|issue| {
            issue.kind == IssueKind::OverBudget && issue.message.contains(&inactive.id)
        }));

        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_pinned_item_is_not_evicted_by_a_put() {
        let dir = temp_base("pin");
        let manager = manager_with(&dir, 10);
        let port = media_port(manager.clone());
        let ttl = Duration::from_secs(60);
        let (pinned, _) = port.put_ephemeral_with(
            MediaKind::Frame,
            &[1; 10],
            ttl,
            T0,
            MediaPutPolicy {
                display: Some(1),
                priority: MediaPriority::Pinned,
            },
            &CapturePolicy::default(),
        );

        let (refused, issues) = port.put_ephemeral_with(
            MediaKind::Frame,
            &[2; 1],
            ttl,
            T0,
            MediaPutPolicy {
                display: Some(2),
                priority: MediaPriority::Normal,
            },
            &CapturePolicy::default(),
        );

        assert!(refused.id.is_empty(), "nothing reclaimable was left");
        assert!(
            issues
                .iter()
                .any(|issue| issue.kind == IssueKind::OverBudget)
        );
        assert!(stored(&manager, &pinned.id));

        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_preexisting_artifact_directory_is_never_touched() {
        let dir = temp_base("artifacts");
        std::fs::create_dir_all(dir.join("media")).unwrap();
        let keep = dir.join("media").join("keep.bin");
        std::fs::write(&keep, b"keep").unwrap();
        let manager = manager_with(&dir, 100);
        let port = media_port(manager.clone());

        port.put_ephemeral_with(
            MediaKind::Frame,
            &[1; 4],
            Duration::from_secs(60),
            T0,
            MediaPutPolicy::default(),
            &CapturePolicy::default(),
        );
        // Force an expired sweep too: the sweep must stay in memory.
        port.put_ephemeral_with(
            MediaKind::Frame,
            &[2; 4],
            Duration::ZERO,
            T0,
            MediaPutPolicy::default(),
            &CapturePolicy::default(),
        );

        assert_eq!(std::fs::read(&keep).unwrap(), b"keep");
        assert!(
            !base_of(&manager).join("media.sqlite3").exists(),
            "the artifact database was never opened"
        );

        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_read_returns_the_requested_range_and_the_total_length() {
        let dir = temp_base("read");
        let manager = manager_with(&dir, 100);
        let port = media_port(manager.clone());
        let (media, _) = port.put_ephemeral_with(
            MediaKind::Frame,
            b"abcdef",
            Duration::from_secs(60),
            T0,
            MediaPutPolicy::default(),
            &CapturePolicy::default(),
        );

        let (range, issues) = port.read_ephemeral(&media.id, 2, 3, T0);
        assert!(issues.is_empty(), "{issues:?}");
        let range = range.expect("the item is held");
        assert_eq!(range.bytes, b"cde");
        assert_eq!(range.total_len, 6);

        let (none, issues) = port.read_ephemeral(&media.id, 7, 3, T0);
        assert!(none.is_none(), "an offset past the end is refused");
        assert!(
            issues.iter().any(|issue| issue.kind == IssueKind::Failed),
            "a live item's bad offset is a range error, not expiry: {issues:?}"
        );

        let (none, issues) = port.read_ephemeral(&media.id, 0, 3, T0 + Duration::from_secs(61));
        assert!(none.is_none());
        assert!(issues.iter().any(|issue| issue.kind == IssueKind::Expired));

        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_port_lease_blocks_put_eviction_until_release() {
        let dir = temp_base("lease");
        let manager = manager_with(&dir, 10);
        let port = media_port(manager.clone());
        let (first, _) = port.put_ephemeral_with(
            MediaKind::Frame,
            &[1; 10],
            Duration::from_secs(60),
            T0,
            MediaPutPolicy::default(),
            &CapturePolicy::default(),
        );
        let (lease, issues) = port.lease_ephemeral(&first.id, T0, Duration::from_secs(60));
        assert!(issues.is_empty(), "{issues:?}");
        let lease = lease.expect("the item is held");

        let (refused, issues) = port.put_ephemeral_with(
            MediaKind::Frame,
            &[2; 1],
            Duration::from_secs(60),
            T0,
            MediaPutPolicy::default(),
            &CapturePolicy::default(),
        );
        assert!(refused.id.is_empty(), "the leased item was not evicted");
        assert!(
            issues
                .iter()
                .any(|issue| issue.kind == IssueKind::OverBudget)
        );
        assert!(stored(&manager, &first.id));

        assert!(port.release_ephemeral(&lease).is_empty());
        let (second, issues) = port.put_ephemeral_with(
            MediaKind::Frame,
            &[2; 1],
            Duration::from_secs(60),
            T0,
            MediaPutPolicy::default(),
            &CapturePolicy::default(),
        );
        assert!(!second.id.is_empty());
        assert!(!stored(&manager, &first.id), "released, then reclaimed");
        assert!(issues.iter().any(|issue| {
            issue.kind == IssueKind::OverBudget && issue.message.contains(&first.id)
        }));

        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_fresh_base_stays_empty_after_puts() {
        let dir = temp_base("empty");
        let manager = manager_with(&dir, 100);
        let port = media_port(manager.clone());

        port.put_ephemeral_with(
            MediaKind::Frame,
            &[1; 4],
            Duration::from_secs(60),
            T0,
            MediaPutPolicy::default(),
            &CapturePolicy::default(),
        );
        port.put_ephemeral_with(
            MediaKind::Frame,
            &[2; 4],
            Duration::ZERO,
            T0,
            MediaPutPolicy::default(),
            &CapturePolicy::default(),
        );

        let entries: Vec<_> = std::fs::read_dir(base_of(&manager))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert!(
            entries.is_empty(),
            "the ephemeral path creates no file: {entries:?}"
        );

        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn the_adapter_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync + ?Sized>() {}
        assert_send_sync::<dyn MediaPort>();
        assert_send_sync::<MediaManagerPort>();
    }
}
