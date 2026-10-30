//! The in-memory evidence cache behind drill-down handles (#4, slice E).
//!
//! The assembler stores every item it emits — and every item it had to truncate or drop — here
//! in full, before the bundle is trimmed, and gives the bundle a handle `h-<session>-<n>`. A
//! later `context.expand` asks this cache for the whole item, so a truncation or a tight budget
//! never loses content the user could still want. The cache belongs to one conversation: it is
//! cleared on a session end or switch, lives in memory only (invariant 4), and is capped with
//! LRU so a long session cannot grow without bound.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

use tweakie_contracts::{Evidence, EvidenceContent, EvidenceHandle};

/// The most items one session keeps. Past it the least recently used is evicted; its handle
/// then answers `None`, which the Hunter reports as `IssueKind::Expired`.
const MAX_ITEMS: usize = 64;

/// The most content bytes one session keeps. Full screenshots dominate, so the item count alone
/// could pin a hundred megabytes of pixels; an item larger than this cap still goes in (a cache
/// of nothing cannot hand back the item the ask just stored), and the next insert makes room.
const MAX_BYTES: usize = 32 * 1024 * 1024;

/// What the Hunter uses to mint a handle and to resolve one later, without naming the cache's
/// concrete type (spec §6 rule 11).
pub trait EvidenceCachePort: Send + Sync {
    /// Stores a copy of `evidence` in full and returns the handle it is stored under.
    fn insert(&self, evidence: &Evidence) -> EvidenceHandle;

    /// The full item behind `handle`, if this session still holds it.
    fn get(&self, handle: &EvidenceHandle) -> Option<Evidence>;
}

/// Session ids across the process: a cleared cache starts a new session, and its new handles
/// can never collide with a handle from before the clear.
static SESSIONS: AtomicU64 = AtomicU64::new(1);

fn next_session() -> u64 {
    SESSIONS.fetch_add(1, Ordering::Relaxed)
}

fn lock<T>(state: &Mutex<T>) -> MutexGuard<'_, T> {
    state.lock().unwrap_or_else(|e| e.into_inner())
}

/// One conversation's evidence, in memory only.
#[derive(Debug)]
pub struct EvidenceCache {
    state: Mutex<State>,
}

#[derive(Debug)]
struct State {
    session: u64,
    next: u64,
    items: HashMap<String, Evidence>,
    /// Least recently inserted or read first.
    order: VecDeque<String>,
    /// The content bytes of everything in `items`.
    bytes: usize,
}

/// What an item adds to the cache: its text or its pixels, the two unbounded fields.
fn item_bytes(evidence: &Evidence) -> usize {
    match &evidence.content {
        EvidenceContent::Text(text) => text.len(),
        EvidenceContent::Image(image) => image.jpeg.len(),
    }
}

impl EvidenceCache {
    /// Opens a cache in a new session.
    pub fn new() -> Self {
        Self {
            state: Mutex::new(State {
                session: next_session(),
                next: 1,
                items: HashMap::new(),
                order: VecDeque::new(),
                bytes: 0,
            }),
        }
    }

    /// Ends this session: every handle minted so far expires, and the next item starts a new
    /// session id at `n = 1`, so a stale handle can never resolve to a later item.
    pub fn clear(&self) {
        let mut state = lock(&self.state);
        state.session = next_session();
        state.next = 1;
        state.items.clear();
        state.order.clear();
        state.bytes = 0;
    }
}

impl Default for EvidenceCache {
    fn default() -> Self {
        Self::new()
    }
}

impl EvidenceCachePort for EvidenceCache {
    fn insert(&self, evidence: &Evidence) -> EvidenceHandle {
        let mut state = lock(&self.state);
        let handle = EvidenceHandle(format!("h-{}-{}", state.session, state.next));
        state.next += 1;
        let mut stored = evidence.clone();
        stored.handle = handle.clone();
        let size = item_bytes(&stored);
        while !state.items.is_empty()
            && (state.items.len() >= MAX_ITEMS || state.bytes.saturating_add(size) > MAX_BYTES)
        {
            let Some(oldest) = state.order.pop_front() else {
                break;
            };
            if let Some(evicted) = state.items.remove(&oldest) {
                state.bytes = state.bytes.saturating_sub(item_bytes(&evicted));
            }
        }
        state.bytes = state.bytes.saturating_add(size);
        state.order.push_back(handle.0.clone());
        state.items.insert(handle.0.clone(), stored);
        handle
    }

    fn get(&self, handle: &EvidenceHandle) -> Option<Evidence> {
        let mut state = lock(&self.state);
        let item = state.items.get(&handle.0)?.clone();
        if let Some(index) = state.order.iter().position(|held| held == &handle.0) {
            state.order.remove(index);
            state.order.push_back(handle.0.clone());
        }
        Some(item)
    }
}

#[cfg(test)]
mod tests {
    use std::time::SystemTime;

    use tweakie_contracts::{
        Budget, CaptureMethod, Confidence, EvidenceContent, Provenance, Redaction, RedactionStatus,
        Tier, Trust,
    };

    use super::*;

    fn text(body: &str) -> Evidence {
        Evidence {
            // A producer's placeholder: the cache replaces it with the handle it mints.
            handle: EvidenceHandle("placeholder".into()),
            tier: Tier::Text,
            content: EvidenceContent::Text(body.into()),
            provenance: Provenance {
                tool: "sensors".into(),
                source: None,
                at: SystemTime::UNIX_EPOCH,
                method: CaptureMethod::Sensor,
                confidence: Confidence::High,
            },
            trust: Trust::Untrusted,
            redaction: Redaction {
                status: RedactionStatus::None,
            },
            cost: Budget::default(),
            estimate_tokens: None,
        }
    }

    /// The `h-<session>-<n>` parts, so a test can tell a new session from the next item.
    fn parts(handle: &EvidenceHandle) -> (&str, &str) {
        let rest = handle.0.strip_prefix("h-").expect("a cache handle");
        rest.rsplit_once('-').expect("session and number")
    }

    #[test]
    fn handles_are_session_scoped_and_sequential() {
        let cache = EvidenceCache::new();
        let first = cache.insert(&text("one"));
        let second = cache.insert(&text("two"));

        let (session, number) = parts(&first);
        assert_eq!(number, "1");
        assert_eq!(parts(&second), (session, "2"));
        assert_eq!(
            cache.get(&first).unwrap().content,
            EvidenceContent::Text("one".into())
        );
        assert_eq!(
            cache.get(&first).unwrap().handle,
            first,
            "the stored item names the handle it is reached by"
        );
    }

    #[test]
    fn a_producer_handle_is_replaced_by_the_minted_one() {
        let cache = EvidenceCache::new();
        let item = text("body");
        let minted = cache.insert(&item);
        assert_ne!(
            minted, item.handle,
            "the producer's placeholder is not kept"
        );
        assert_eq!(
            cache.get(&item.handle),
            None,
            "and it never resolves in the cache"
        );
    }

    #[test]
    fn clearing_ends_the_session_and_starts_a_new_one() {
        let cache = EvidenceCache::new();
        let old = cache.insert(&text("old"));
        cache.clear();

        assert_eq!(cache.get(&old), None, "a cleared handle is gone");
        let fresh = cache.insert(&text("fresh"));
        let (old_session, _) = parts(&old);
        let (new_session, number) = parts(&fresh);
        assert_ne!(old_session, new_session, "the session id changed");
        assert_eq!(number, "1", "the new session counts from its first item");
    }

    #[test]
    fn two_caches_never_share_a_handle() {
        let first = EvidenceCache::new().insert(&text("a"));
        let second = EvidenceCache::new().insert(&text("b"));
        assert_ne!(parts(&first).0, parts(&second).0);
    }

    #[test]
    fn the_cache_is_bounded_by_bytes_as_well_as_items() {
        let cache = EvidenceCache::new();
        // Two items, each over half the byte cap: the second insert has to make room.
        let big = "x".repeat(MAX_BYTES / 2 + 1);
        let first = cache.insert(&text(&big));
        let second = cache.insert(&text(&big));
        assert_eq!(cache.get(&first), None, "the older item gave way");
        assert!(cache.get(&second).is_some());

        // One item larger than the whole cap is still kept: the ask that just stored it must be
        // able to expand it.
        cache.clear();
        let huge = "y".repeat(MAX_BYTES + 1);
        let only = cache.insert(&text(&huge));
        assert!(cache.get(&only).is_some());
    }

    #[test]
    fn the_least_recently_used_item_is_evicted() {
        let cache = EvidenceCache::new();
        let handles: Vec<EvidenceHandle> = (0..MAX_ITEMS)
            .map(|n| cache.insert(&text(&n.to_string())))
            .collect();

        assert!(cache.get(&handles[0]).is_some(), "a read keeps the item");
        let extra = cache.insert(&text("extra"));

        assert!(
            cache.get(&handles[1]).is_none(),
            "the next oldest item made room"
        );
        assert!(
            cache.get(&handles[0]).is_some(),
            "the one just read survived"
        );
        assert!(cache.get(&extra).is_some());
        assert!(
            cache.get(&handles[MAX_ITEMS - 1]).is_some(),
            "the newest item before the insert survives"
        );
    }
}
