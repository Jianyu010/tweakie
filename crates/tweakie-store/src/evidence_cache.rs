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
    /// The session inserts are currently attributed to, captured when an ask starts.
    fn session(&self) -> u64;

    /// Stores every item of one assembly and returns a handle for each, or `None` for each when
    /// `session` is no longer current: a hunt abandoned by a new ask or a conversation switch
    /// must not write its evidence into the next session (#4, slice E). Older entries make room;
    /// an assembly larger than the cap is still held whole, so every handle the hunt emits
    /// resolves, and the next assembly evicts it in turn.
    fn insert_all(&self, session: u64, items: &[&Evidence]) -> Vec<Option<EvidenceHandle>>;

    /// Stores one item, for a caller that has no assembly.
    fn insert(&self, session: u64, evidence: &Evidence) -> Option<EvidenceHandle> {
        self.insert_all(session, &[evidence])
            .into_iter()
            .next()
            .flatten()
    }

    /// Stores one item without evicting any handle in `keep` — the items the bundle still
    /// carries — and returns `None` when the cache has no other entry to make room with. A
    /// caller that mints an item after the assembly (the cross-turn diff, #4 slice F) uses this
    /// so it can never take a handle out from under the bundle it is part of: giving up the
    /// item is always better than leaving an emitted handle unanswered. The default refuses,
    /// because only a cache that knows its own eviction order can promise this.
    fn insert_keeping(
        &self,
        session: u64,
        evidence: &Evidence,
        keep: &[EvidenceHandle],
    ) -> Option<EvidenceHandle> {
        let _ = (session, evidence, keep);
        None
    }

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

/// Stores one item under a freshly minted handle and returns that handle.
fn store(state: &mut State, evidence: &Evidence) -> EvidenceHandle {
    let handle = EvidenceHandle(format!("h-{}-{}", state.session, state.next));
    state.next += 1;
    let mut stored = evidence.clone();
    stored.handle = handle.clone();
    state.bytes = state.bytes.saturating_add(item_bytes(evidence));
    state.order.push_back(handle.0.clone());
    state.items.insert(handle.0.clone(), stored);
    handle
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
    fn session(&self) -> u64 {
        lock(&self.state).session
    }

    fn insert_all(&self, session: u64, items: &[&Evidence]) -> Vec<Option<EvidenceHandle>> {
        // An empty assembly makes room for nothing: without this, a cache left over the cap by
        // an earlier oversized assembly would evict a live item for zero new ones.
        if items.is_empty() {
            return Vec::new();
        }
        let mut state = lock(&self.state);
        if state.session != session {
            return vec![None; items.len()];
        }
        // Reserve the whole assembly before inserting any of it, so the insert loop never
        // evicts an item this same assembly already added: the highest-ranked items would be
        // the first to go, and the bundle would carry handles that already answer `None`.
        // An assembly bigger than the cap is still admitted whole; the next one makes room.
        let sizes: Vec<usize> = items.iter().map(|item| item_bytes(item)).collect();
        let batch_bytes = sizes.iter().copied().fold(0, usize::saturating_add);
        while !state.items.is_empty()
            && (state.items.len().saturating_add(items.len()) > MAX_ITEMS
                || state.bytes.saturating_add(batch_bytes) > MAX_BYTES)
        {
            let Some(oldest) = state.order.pop_front() else {
                break;
            };
            if let Some(evicted) = state.items.remove(&oldest) {
                state.bytes = state.bytes.saturating_sub(item_bytes(&evicted));
            }
        }
        items
            .iter()
            .map(|evidence| Some(store(&mut state, evidence)))
            .collect()
    }

    fn insert_keeping(
        &self,
        session: u64,
        evidence: &Evidence,
        keep: &[EvidenceHandle],
    ) -> Option<EvidenceHandle> {
        let mut state = lock(&self.state);
        if state.session != session {
            return None;
        }
        let size = item_bytes(evidence);
        // Evict only entries the bundle no longer carries: the oldest one first, as the ordinary
        // admission does, but never a handle the caller says is live. An empty cache still takes
        // an item larger than the byte cap, as `insert_all` does.
        //
        // The candidates are chosen before anything is removed: a refusal must leave the cache
        // exactly as it found it, or the turn pays for entries it did not get an item from.
        let mut evictions = Vec::new();
        let mut items = state.items.len();
        let mut bytes = state.bytes;
        if items > 0 {
            for held in &state.order {
                if items.saturating_add(1) <= MAX_ITEMS && bytes.saturating_add(size) <= MAX_BYTES {
                    break;
                }
                if keep.iter().any(|handle| &handle.0 == held) {
                    continue;
                }
                if let Some(item) = state.items.get(held) {
                    items -= 1;
                    bytes = bytes.saturating_sub(item_bytes(item));
                    evictions.push(held.clone());
                }
            }
            if items.saturating_add(1) > MAX_ITEMS || bytes.saturating_add(size) > MAX_BYTES {
                return None;
            }
        }
        for handle in evictions {
            if let Some(evicted) = state.items.remove(&handle) {
                state.bytes = state.bytes.saturating_sub(item_bytes(&evicted));
            }
            if let Some(index) = state.order.iter().position(|held| held == &handle) {
                state.order.remove(index);
            }
        }
        Some(store(&mut state, evidence))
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

    /// One item in the cache's current session.
    fn put(cache: &EvidenceCache, item: &Evidence) -> EvidenceHandle {
        cache
            .insert(cache.session(), item)
            .expect("the test session is current")
    }

    #[test]
    fn handles_are_session_scoped_and_sequential() {
        let cache = EvidenceCache::new();
        let first = put(&cache, &text("one"));
        let second = put(&cache, &text("two"));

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
        let minted = put(&cache, &item);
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
        let old = put(&cache, &text("old"));
        cache.clear();

        assert_eq!(cache.get(&old), None, "a cleared handle is gone");
        let fresh = put(&cache, &text("fresh"));
        let (old_session, _) = parts(&old);
        let (new_session, number) = parts(&fresh);
        assert_ne!(old_session, new_session, "the session id changed");
        assert_eq!(number, "1", "the new session counts from its first item");
    }

    #[test]
    fn two_caches_never_share_a_handle() {
        let first_cache = EvidenceCache::new();
        let second_cache = EvidenceCache::new();
        let first = put(&first_cache, &text("a"));
        let second = put(&second_cache, &text("b"));
        assert_ne!(parts(&first).0, parts(&second).0);
    }

    #[test]
    fn a_stale_session_cannot_insert() {
        let cache = EvidenceCache::new();
        let stale = cache.session();
        cache.clear();

        assert_eq!(
            cache.insert(stale, &text("previous ask")),
            None,
            "the hunt started before the switch gets no handle"
        );
        let current = put(&cache, &text("this ask"));
        assert_ne!(
            parts(&current).0.parse::<u64>().unwrap(),
            stale,
            "the new session is the one that got the item"
        );
    }

    #[test]
    fn the_cache_is_bounded_by_bytes_as_well_as_items() {
        let cache = EvidenceCache::new();
        // Two items, each over half the byte cap: the second insert has to make room.
        let big = "x".repeat(MAX_BYTES / 2 + 1);
        let first = put(&cache, &text(&big));
        let second = put(&cache, &text(&big));
        assert_eq!(cache.get(&first), None, "the older item gave way");
        assert!(cache.get(&second).is_some());

        // One item larger than the whole cap is still kept: the ask that just stored it must be
        // able to expand it.
        cache.clear();
        let huge = "y".repeat(MAX_BYTES + 1);
        let only = put(&cache, &text(&huge));
        assert!(cache.get(&only).is_some());
    }

    #[test]
    fn one_assembly_is_admitted_whole_even_past_the_caps() {
        let cache = EvidenceCache::new();
        // More items than the cache keeps, inserted as one assembly: none of the assembly's own
        // entries may be evicted while the later ones are still going in.
        let items: Vec<Evidence> = (0..MAX_ITEMS + 1).map(|n| text(&n.to_string())).collect();
        let refs: Vec<&Evidence> = items.iter().collect();
        let handles = cache.insert_all(cache.session(), &refs);
        assert_eq!(handles.len(), items.len());
        for handle in &handles {
            assert!(
                cache.get(handle.as_ref().unwrap()).is_some(),
                "every handle the assembly emits resolves"
            );
        }

        // The next assembly makes room by evicting the oldest entries of the previous one.
        let next = put(&cache, &text("next"));
        assert_eq!(
            cache.get(handles[0].as_ref().unwrap()),
            None,
            "the oldest entry of the earlier assembly is the one that gave way"
        );
        assert!(cache.get(&next).is_some());

        // The same for bytes: two items over half the cap each, stored as one assembly.
        let big = "x".repeat(MAX_BYTES / 2 + 1);
        let oversized = [text(&big), text(&big)];
        let refs: Vec<&Evidence> = oversized.iter().collect();
        let handles = cache.insert_all(cache.session(), &refs);
        for handle in &handles {
            assert!(cache.get(handle.as_ref().unwrap()).is_some());
        }
    }

    #[test]
    fn an_empty_assembly_evicts_nothing() {
        let cache = EvidenceCache::new();
        // A single item over the byte cap is admitted whole, leaving the cache over its cap.
        let huge = "y".repeat(MAX_BYTES + 1);
        let kept = put(&cache, &text(&huge));
        assert!(cache.insert_all(cache.session(), &[]).is_empty());
        assert!(
            cache.get(&kept).is_some(),
            "an empty assembly must not evict a live item"
        );

        // The same after an item-count oversized assembly.
        cache.clear();
        let items: Vec<Evidence> = (0..MAX_ITEMS + 1).map(|n| text(&n.to_string())).collect();
        let refs: Vec<&Evidence> = items.iter().collect();
        let handles = cache.insert_all(cache.session(), &refs);
        assert!(cache.insert_all(cache.session(), &[]).is_empty());
        assert!(
            handles
                .iter()
                .all(|handle| cache.get(handle.as_ref().unwrap()).is_some()),
            "the admitted assembly is still whole"
        );
    }

    #[test]
    fn an_insert_keeping_a_live_handle_evicts_an_older_entry_instead() {
        let cache = EvidenceCache::new();
        let older = put(&cache, &text("an earlier turn"));
        let items: Vec<Evidence> = (0..MAX_ITEMS - 1).map(|n| text(&n.to_string())).collect();
        let refs: Vec<&Evidence> = items.iter().collect();
        let assembly = cache.insert_all(cache.session(), &refs);
        // The cache is exactly full and every assembly item is live.
        let keep: Vec<EvidenceHandle> = assembly.iter().flatten().cloned().collect();

        let minted = cache
            .insert_keeping(cache.session(), &text("the diff"), &keep)
            .expect("the earlier entry makes room");

        assert_eq!(
            cache.get(&older),
            None,
            "the entry the bundle dropped gave way"
        );
        assert!(cache.get(&minted).is_some());
        assert!(
            keep.iter().all(|handle| cache.get(handle).is_some()),
            "every live handle still resolves"
        );
    }

    #[test]
    fn an_insert_keeping_refuses_when_every_entry_is_live() {
        let cache = EvidenceCache::new();
        let items: Vec<Evidence> = (0..MAX_ITEMS).map(|n| text(&n.to_string())).collect();
        let refs: Vec<&Evidence> = items.iter().collect();
        let assembly = cache.insert_all(cache.session(), &refs);
        let keep: Vec<EvidenceHandle> = assembly.iter().flatten().cloned().collect();

        assert_eq!(
            cache.insert_keeping(cache.session(), &text("the diff"), &keep),
            None,
            "it gives up rather than take back a live handle"
        );
        assert!(
            keep.iter().all(|handle| cache.get(handle).is_some()),
            "the assembly is untouched"
        );

        // The byte cap behaves the same: an item admitted whole past it leaves no room.
        cache.clear();
        let huge = put(&cache, &text(&"y".repeat(MAX_BYTES + 1)));
        assert_eq!(
            cache.insert_keeping(
                cache.session(),
                &text("the diff"),
                std::slice::from_ref(&huge)
            ),
            None
        );
        assert!(cache.get(&huge).is_some());

        // Nothing marked live is a caller saying nothing will be expanded: the oldest entry
        // makes room as usual.
        cache.clear();
        let items: Vec<Evidence> = (0..MAX_ITEMS).map(|n| text(&n.to_string())).collect();
        let refs: Vec<&Evidence> = items.iter().collect();
        let assembly = cache.insert_all(cache.session(), &refs);
        assert!(
            cache
                .insert_keeping(cache.session(), &text("the diff"), &[])
                .is_some()
        );
        assert_eq!(
            cache.get(assembly[0].as_ref().unwrap()),
            None,
            "with nothing declared live, the oldest entry gave way"
        );
    }

    #[test]
    fn a_refused_insert_keeping_evicts_nothing() {
        let cache = EvidenceCache::new();
        // One oversized item admitted whole in the same assembly as two small ones: the cache
        // is over its byte cap, so a later insert cannot fit even after every live-safe eviction.
        let huge = text(&"y".repeat(MAX_BYTES + 1));
        let first = text("first");
        let second = text("second");
        let items = [&huge, &first, &second];
        let handles = cache.insert_all(cache.session(), &items);
        let huge_handle = handles[0].clone().unwrap();
        let first_handle = handles[1].clone().unwrap();
        let keep = [huge_handle, handles[2].clone().unwrap()];

        assert_eq!(
            cache.insert_keeping(cache.session(), &text("third"), &keep),
            None,
            "the keep set leaves no room"
        );
        assert!(
            cache.get(&first_handle).is_some(),
            "a refused insert must not have evicted the entry it tried to make room with"
        );
    }

    #[test]
    fn an_insert_keeping_an_empty_cache_admits_an_oversized_item() {
        let cache = EvidenceCache::new();
        let huge = text(&"y".repeat(MAX_BYTES + 1));
        let minted = cache.insert_keeping(cache.session(), &huge, &[]);
        assert!(
            minted.is_some_and(|handle| cache.get(&handle).is_some()),
            "as `insert_all` does: a cache of nothing still takes the item that asks"
        );
    }

    #[test]
    fn the_least_recently_used_item_is_evicted() {
        let cache = EvidenceCache::new();
        let handles: Vec<EvidenceHandle> = (0..MAX_ITEMS)
            .map(|n| put(&cache, &text(&n.to_string())))
            .collect();

        assert!(cache.get(&handles[0]).is_some(), "a read keeps the item");
        let extra = put(&cache, &text("extra"));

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
