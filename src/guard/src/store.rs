//! The persisted side of Guard (data ownership: guard owns grants, budgets and the audit): a
//! JSON policy file and an append-only JSONL audit log under the app data directory. Both are
//! plain files, so this module uses only `std`; the caller supplies the paths.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::SystemTime;

use contracts::{ActMode, ActionGrant, ActionPolicy, Issue, IssueKind, TraceEvent};

use crate::api::{ActionPolicyPort, AuditPort, MAX_AUTHORIZATION_BUDGET};
use crate::grants::granted_mode;

fn failed(what: &str, error: impl std::fmt::Display) -> Issue {
    Issue::new(IssueKind::Failed, format!("{what}: {error}"))
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The action policy file. A missing file is the default-deny policy; a file that cannot be read
/// or parsed fails closed to default-deny and reports why, so a typo never widens access.
pub struct PolicyStore {
    path: PathBuf,
    loaded: Mutex<Loaded>,
}

/// What `policy()` last saw on disk. `stamp` identifies the file version (a check re-reads only
/// when it changes); `stale` marks a fail-closed fallback after a failed read, so the next call
/// retries instead of trusting it.
struct Loaded {
    policy: ActionPolicy,
    stamp: Option<Stamp>,
    note: Option<String>,
    stale: bool,
}

/// Cheap identity of a policy file version: its size and modification time. A revoke edit
/// changes at least one of them; NTFS and APFS timestamps are fine enough for this.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Stamp {
    modified: Option<SystemTime>,
    len: u64,
}

impl PolicyStore {
    pub fn open(path: PathBuf) -> (Self, Option<Issue>) {
        let loaded = Self::load(&path);
        let note = loaded
            .note
            .as_ref()
            .map(|note| Issue::new(IssueKind::Failed, note.clone()));
        (
            Self {
                path,
                loaded: Mutex::new(loaded),
            },
            note,
        )
    }

    fn load(path: &Path) -> Loaded {
        let mut loaded = Loaded {
            policy: ActionPolicy::default(),
            stamp: None,
            note: None,
            stale: false,
        };
        Self::refresh(path, &mut loaded);
        loaded
    }

    fn stamp(path: &Path) -> std::io::Result<Option<Stamp>> {
        match fs::metadata(path) {
            Ok(meta) => Ok(Some(Stamp {
                modified: meta.modified().ok(),
                len: meta.len(),
            })),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn unreadable(error: impl std::fmt::Display) -> String {
        format!("the action policy file could not be read, so every action is refused: {error}")
    }

    /// Re-reads the file when its stamp changed or a previous read failed. A missing file is
    /// default-deny with no note; a parse or read error is default-deny with a note, so nothing
    /// ever widens access and the panel can say why.
    fn refresh(path: &Path, loaded: &mut Loaded) {
        let stamp = match Self::stamp(path) {
            Ok(stamp) => stamp,
            Err(error) => {
                *loaded = Loaded {
                    policy: ActionPolicy::default(),
                    stamp: None,
                    note: Some(Self::unreadable(error)),
                    stale: true,
                };
                return;
            }
        };
        if !loaded.stale && stamp == loaded.stamp {
            return;
        }
        loaded.stamp = stamp;
        loaded.stale = false;
        let Some(_) = stamp else {
            *loaded = Loaded {
                policy: ActionPolicy::default(),
                stamp: None,
                note: None,
                stale: false,
            };
            return;
        };
        match fs::read(path) {
            Ok(bytes) => match serde_json::from_slice::<ActionPolicy>(&bytes) {
                Ok(policy) => {
                    loaded.policy = policy;
                    loaded.note = None;
                }
                Err(error) => {
                    loaded.policy = ActionPolicy::default();
                    loaded.note = Some(Self::unreadable(error));
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                *loaded = Loaded {
                    policy: ActionPolicy::default(),
                    stamp: None,
                    note: None,
                    stale: false,
                };
            }
            Err(error) => {
                *loaded = Loaded {
                    policy: ActionPolicy::default(),
                    stamp,
                    note: Some(Self::unreadable(error)),
                    stale: true,
                };
            }
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Writes the policy through a temporary file in the same directory and a rename, so a
    /// reader never sees a half-written file. Failure leaves the previous file in place.
    fn write(path: &Path, policy: &ActionPolicy) -> Result<(), Issue> {
        let parent = path
            .parent()
            .ok_or_else(|| failed("the action policy path has no directory", "?"))?;
        fs::create_dir_all(parent)
            .map_err(|error| failed("could not create the action policy directory", error))?;
        let bytes = serde_json::to_vec_pretty(policy)
            .map_err(|error| failed("could not encode the action policy", error))?;
        let temp = path.with_extension("json.tmp");
        fs::write(&temp, &bytes)
            .map_err(|error| failed("could not write the action policy", error))?;
        fs::rename(&temp, path)
            .map_err(|error| failed("could not replace the action policy", error))?;
        Ok(())
    }
}

impl ActionPolicyPort for PolicyStore {
    /// The live policy: each call checks the file's stamp (one `metadata` call, no read) and
    /// re-reads only when it changed, so a hand edit (a revoked grant, a tightened budget,
    /// `stopped: true`) applies on the next check without a restart. A missing file is
    /// default-deny, exactly as at startup, so deleting it revokes access immediately; a file
    /// that cannot be read or parsed fails closed to default-deny with a note, and the next call
    /// retries a failed read.
    fn policy(&self) -> ActionPolicy {
        let mut loaded = lock(&self.loaded);
        Self::refresh(&self.path, &mut loaded);
        loaded.policy.clone()
    }

    /// The note follows the file too, so it is current even when the caller never asked for the
    /// policy in this pass (the panel reads `stopped()` first, which short-circuits on a runtime
    /// stop and would otherwise leave the note stale).
    fn note(&self) -> Option<String> {
        let mut loaded = lock(&self.loaded);
        Self::refresh(&self.path, &mut loaded);
        loaded.note.clone()
    }

    /// A note exists only for a read or parse failure (a missing file is plain default-deny),
    /// so the gate refuses rather than offering to authorize over the empty fallback.
    fn fail_closed(&self) -> bool {
        let mut loaded = lock(&self.loaded);
        Self::refresh(&self.path, &mut loaded);
        loaded.note.is_some()
    }

    /// Only the e-stop flag is Guard's to write, so the file is re-read first: a policy the user
    /// hand-edited while Tweakie ran keeps its grants, budgets and irreversible list, and the
    /// write replaces the flag alone. A file deleted while Tweakie ran stays deleted-in-effect:
    /// the stop is written over the default-deny policy, never over the remembered grants, so
    /// deleting the file still revokes access. A failed write leaves the file unchanged, so the
    /// panel and the gate keep describing the policy that is stored.
    fn set_stopped(&self, stopped: bool) -> Result<(), Issue> {
        let mut loaded = lock(&self.loaded);
        let mut stored = match fs::read(&self.path) {
            Ok(bytes) => serde_json::from_slice::<ActionPolicy>(&bytes).map_err(|error| {
                failed(
                    "the action policy file could not be read, so the e-stop could not be stored",
                    error,
                )
            })?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => ActionPolicy::default(),
            Err(error) => {
                return Err(failed(
                    "the action policy file could not be read, so the e-stop could not be stored",
                    error,
                ));
            }
        };
        stored.stopped = stopped;
        Self::write(&self.path, &stored)?;
        *loaded = Loaded {
            policy: stored,
            stamp: Self::stamp(&self.path).ok().flatten(),
            note: None,
            stale: false,
        };
        Ok(())
    }

    /// An "always" authorization: re-read the file like `set_stopped`, then replace the same
    /// app + verb + mode grant with one carrying Guard's budget. A multi-verb grant loses
    /// only the authorized verb, so authorizing `click` never widens or revokes `type`. An
    /// absent or out-of-bounds budget is refused before the file is touched, because an
    /// authorization without a bound would be an unlimited permission.
    fn set_grant(&self, grant: &ActionGrant) -> Result<(), Issue> {
        let bounded = grant.budget.is_some_and(|budget| {
            budget.per_session > 0
                && budget.per_hour > 0
                && budget.per_session <= MAX_AUTHORIZATION_BUDGET.per_session
                && budget.per_hour <= MAX_AUTHORIZATION_BUDGET.per_hour
        });
        if !bounded {
            return Err(Issue::new(
                IssueKind::PermissionDenied,
                "an always authorization needs a bounded action budget",
            ));
        }
        if grant.app.trim().is_empty()
            || grant.verbs.is_empty()
            || grant.verbs.iter().any(|verb| verb.trim().is_empty())
        {
            return Err(Issue::new(
                IssueKind::PermissionDenied,
                "an always authorization names an empty app or verb",
            ));
        }
        let mut loaded = lock(&self.loaded);
        let mut stored = match fs::read(&self.path) {
            Ok(bytes) => serde_json::from_slice::<ActionPolicy>(&bytes).map_err(|error| {
                failed(
                    "the action policy file could not be read, so the authorization could not be stored",
                    error,
                )
            })?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => ActionPolicy::default(),
            Err(error) => {
                return Err(failed(
                    "the action policy file could not be read, so the authorization could not be stored",
                    error,
                ));
            }
        };
        let mode = granted_mode(grant);
        let mut emptied = Vec::new();
        for (index, existing) in stored.grants.iter_mut().enumerate() {
            if existing.app != grant.app || granted_mode(existing) != mode {
                continue;
            }
            let before = existing.verbs.len();
            existing
                .verbs
                .retain(|verb| !grant.verbs.iter().any(|authorized| authorized == verb));
            if before > 0 && existing.verbs.is_empty() {
                emptied.push(index);
            }
        }
        for index in emptied.into_iter().rev() {
            stored.grants.remove(index);
        }
        stored.grants.push(grant.clone());
        Self::write(&self.path, &stored)?;
        *loaded = Loaded {
            policy: stored,
            stamp: Self::stamp(&self.path).ok().flatten(),
            note: None,
            stale: false,
        };
        Ok(())
    }

    /// Removes `verbs` from the standing grant for `app` in `mode`, dropping the grant when no
    /// usable verb is left; an empty `verbs` removes the matching grants that have no usable
    /// verb. A
    /// missing file or a grant that is
    /// already gone is an idempotent success that reports `false`: the user asked for the
    /// permission to be absent, and it is. A no-op leaves the memo alone, so the next `policy()`
    /// re-checks the file instead of pinning content read before a hand edit.
    fn revoke_grant(&self, app: &str, verbs: &[String], mode: ActMode) -> Result<bool, Issue> {
        if app.trim().is_empty() || verbs.iter().any(|verb| verb.trim().is_empty()) {
            return Err(Issue::new(
                IssueKind::PermissionDenied,
                "the revoke names an empty app or verb",
            ));
        }
        let mut loaded = lock(&self.loaded);
        let mut stored = match fs::read(&self.path) {
            Ok(bytes) => serde_json::from_slice::<ActionPolicy>(&bytes).map_err(|error| {
                failed(
                    "the action policy file could not be read, so the grant could not be revoked",
                    error,
                )
            })?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Self::refresh(&self.path, &mut loaded);
                return Ok(false);
            }
            Err(error) => {
                return Err(failed(
                    "the action policy file could not be read, so the grant could not be revoked",
                    error,
                ));
            }
        };
        let mut emptied = Vec::new();
        let mut changed = false;
        for (index, existing) in stored.grants.iter_mut().enumerate() {
            if existing.app != app || granted_mode(existing) != mode {
                continue;
            }
            if verbs.is_empty() {
                // The row that offers this has no usable verb, so withdraw only the grants that
                // likewise cover nothing; a grant with a real verb for the same app and mode was
                // not what the user selected and stays.
                if existing.verbs.iter().all(|verb| verb.trim().is_empty()) {
                    emptied.push(index);
                    changed = true;
                }
                continue;
            }
            let before = existing.verbs.len();
            existing
                .verbs
                .retain(|verb| !verbs.iter().any(|revoked| revoked == verb));
            // The row lists only usable verbs, so a blank leftover like ["click", ""] would
            // otherwise survive as a verb-less row that one Revoke was supposed to remove. Only
            // a grant this revoke changed is queued; an untouched blank row is not ours to drop.
            if existing.verbs.len() != before {
                changed = true;
                if existing.verbs.iter().all(|verb| verb.trim().is_empty()) {
                    emptied.push(index);
                }
            }
        }
        if changed {
            for index in emptied.into_iter().rev() {
                stored.grants.remove(index);
            }
            Self::write(&self.path, &stored)?;
            *loaded = Loaded {
                policy: stored,
                stamp: Self::stamp(&self.path).ok().flatten(),
                note: None,
                stale: false,
            };
        }
        Ok(changed)
    }
}

/// The append-only audit log: one JSON line per event. It is opened on the first append, so a
/// session that never acts creates no file.
pub struct AuditLog {
    path: PathBuf,
    file: Mutex<Option<File>>,
}

impl AuditLog {
    pub fn open(path: PathBuf) -> Self {
        Self {
            path,
            file: Mutex::new(None),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl AuditPort for AuditLog {
    fn append(&self, event: TraceEvent) -> Result<(), Issue> {
        let mut line = serde_json::to_vec(&event)
            .map_err(|error| failed("could not encode the audit line", error))?;
        line.push(b'\n');
        let mut slot = lock(&self.file);
        if slot.is_none() {
            if let Some(parent) = self.path.parent() {
                fs::create_dir_all(parent)
                    .map_err(|error| failed("could not create the audit directory", error))?;
            }
            let file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)
                .map_err(|error| failed("could not open the audit log", error))?;
            *slot = Some(file);
        }
        let file = slot.as_mut().expect("the audit log was just opened");
        // A failed write after `write_all` may have left a partial line; the next append still
        // goes to the end, and the error keeps the caller fail-closed.
        file.write_all(&line)
            .and_then(|()| file.flush())
            .map_err(|error| failed("could not append the audit line", error))
    }
}

#[cfg(test)]
mod tests {
    use std::io::Read;
    use std::time::{Duration, UNIX_EPOCH};

    use super::*;
    use contracts::{ActMode, ActionBudget, ActionGrant};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("tweakie-guard-{name}-{}", uuid::Uuid::new_v4()));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn join(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn granted() -> ActionPolicy {
        ActionPolicy {
            grants: vec![ActionGrant {
                app: "com.apple.TextEdit".into(),
                verbs: vec!["invoke".into()],
                mode: Some(ActMode::Inline),
                budget: None,
            }],
            ..ActionPolicy::default()
        }
    }

    fn authorized(verb: &str) -> ActionGrant {
        ActionGrant {
            app: "com.apple.TextEdit".into(),
            verbs: vec![verb.into()],
            mode: Some(ActMode::Inline),
            budget: Some(ActionBudget {
                per_session: 3,
                per_hour: 15,
            }),
        }
    }

    fn trace(message: &str) -> TraceEvent {
        TraceEvent {
            at: UNIX_EPOCH + Duration::from_secs(1),
            source: "guard".into(),
            message: message.into(),
        }
    }

    #[test]
    fn a_missing_policy_file_is_default_deny_without_a_note() {
        let dir = TempDir::new("missing");
        let (store, note) = PolicyStore::open(dir.join("policy.json"));
        assert!(note.is_none());
        assert_eq!(store.policy(), ActionPolicy::default());
        assert!(!store.policy().stopped);
        // Default-deny is the policy, not a failure: the gate may still offer an authorization.
        assert!(!store.fail_closed());
    }

    #[test]
    fn an_unreadable_policy_file_fails_closed_with_a_note() {
        let dir = TempDir::new("broken");
        let path = dir.join("policy.json");
        fs::write(&path, b"{ not json").unwrap();
        let (store, note) = PolicyStore::open(path);
        assert!(note.is_some());
        assert_eq!(store.policy(), ActionPolicy::default());
        // The empty fallback must refuse actions rather than offer to authorize over it.
        assert!(store.fail_closed());
    }

    #[test]
    fn the_live_note_follows_the_file() {
        let dir = TempDir::new("live-note");
        let path = dir.join("policy.json");
        fs::write(&path, b"{ half-written").unwrap();
        let (store, note) = PolicyStore::open(path.clone());
        assert!(note.is_some());
        assert!(store.note().is_some());
        assert_eq!(store.policy(), ActionPolicy::default());
        assert!(store.fail_closed());

        // Fixing the file clears the fail-closed state and its note without a restart.
        PolicyStore::write(&path, &granted()).unwrap();
        assert_eq!(store.policy().grants.len(), 1);
        assert!(store.note().is_none());
        assert!(!store.fail_closed());
    }

    #[test]
    fn a_policy_round_trips_and_the_stop_is_stored() {
        let dir = TempDir::new("round-trip");
        let path = dir.join("policy.json");
        // The grants a hand-edited file carries survive the store.
        let mut policy = granted();
        policy.budget.per_session = 3;
        PolicyStore::write(&path, &policy).unwrap();
        let (store, note) = PolicyStore::open(path.clone());
        assert!(note.is_none());
        assert_eq!(store.policy(), policy);

        store.set_stopped(true).unwrap();
        assert!(store.policy().stopped);
        let (reopened, note) = PolicyStore::open(path);
        assert!(note.is_none());
        assert!(reopened.policy().stopped);
        assert_eq!(reopened.policy().grants, policy.grants);
    }

    #[test]
    fn a_hand_edit_made_after_open_survives_the_stop_write() {
        let dir = TempDir::new("hand-edit");
        let path = dir.join("policy.json");
        PolicyStore::write(&path, &granted()).unwrap();
        let (store, note) = PolicyStore::open(path.clone());
        assert!(note.is_none());
        assert_eq!(store.policy().grants.len(), 1);

        // The user revokes the grant by editing the file while Tweakie runs.
        PolicyStore::write(&path, &ActionPolicy::default()).unwrap();
        store.set_stopped(true).unwrap();

        let (reopened, note) = PolicyStore::open(path);
        assert!(note.is_none());
        assert!(reopened.policy().stopped);
        assert!(reopened.policy().grants.is_empty());
    }

    #[test]
    fn a_hand_edit_takes_effect_without_a_restart() {
        let dir = TempDir::new("live-edit");
        let path = dir.join("policy.json");
        PolicyStore::write(&path, &granted()).unwrap();
        let (store, note) = PolicyStore::open(path.clone());
        assert!(note.is_none());
        assert_eq!(store.policy().grants.len(), 1);

        // Revoking the grant by hand applies to the live gate, not just the next start.
        PolicyStore::write(&path, &ActionPolicy::default()).unwrap();
        assert!(store.policy().grants.is_empty());
    }

    #[test]
    fn a_live_policy_that_stops_parsing_or_goes_away_fails_closed() {
        let dir = TempDir::new("live-broken");
        let path = dir.join("policy.json");
        PolicyStore::write(&path, &granted()).unwrap();
        let (store, note) = PolicyStore::open(path.clone());
        assert!(note.is_none());

        fs::write(&path, b"{ half-written").unwrap();
        assert_eq!(store.policy(), ActionPolicy::default());

        fs::remove_file(&path).unwrap();
        assert_eq!(store.policy(), ActionPolicy::default());
    }

    #[test]
    fn a_deleted_policy_file_stays_default_deny_through_the_stop() {
        let dir = TempDir::new("deleted-policy");
        let path = dir.join("policy.json");
        PolicyStore::write(&path, &granted()).unwrap();
        let (store, note) = PolicyStore::open(path.clone());
        assert!(note.is_none());

        // Deleting the file is the documented reset to default-deny, even while Tweakie runs.
        fs::remove_file(&path).unwrap();
        store.set_stopped(true).unwrap();

        let (reopened, note) = PolicyStore::open(path);
        assert!(note.is_none());
        assert!(reopened.policy().stopped);
        assert!(reopened.policy().grants.is_empty());
    }

    #[test]
    fn an_invalid_policy_file_is_not_overwritten_by_the_stop() {
        let dir = TempDir::new("invalid-stop");
        let path = dir.join("policy.json");
        fs::write(&path, b"{ hand edit in progress").unwrap();
        let (store, note) = PolicyStore::open(path.clone());
        assert!(note.is_some());
        assert!(store.set_stopped(true).is_err());
        assert!(!store.policy().stopped);
        assert_eq!(fs::read(&path).unwrap(), b"{ hand edit in progress");
    }

    #[test]
    fn a_failed_stop_write_keeps_the_previous_value() {
        let dir = TempDir::new("unwritable-policy");
        // A directory where the file should be makes both the temp write and the rename fail.
        let path = dir.join("policy.json");
        fs::create_dir_all(&path).unwrap();
        let store = PolicyStore {
            loaded: Mutex::new(PolicyStore::load(&path)),
            path: path.clone(),
        };
        assert!(store.set_stopped(true).is_err());
        assert!(!store.policy().stopped);
    }

    #[test]
    fn the_audit_appends_one_json_line_per_event() {
        let dir = TempDir::new("audit");
        let path = dir.join("audit.jsonl");
        let log = AuditLog::open(path.clone());
        log.append(trace("the action e-stop is set")).unwrap();
        log.append(trace("the action e-stop clear is requested"))
            .unwrap();
        drop(log);

        let mut text = String::new();
        File::open(&path)
            .unwrap()
            .read_to_string(&mut text)
            .unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        let first: TraceEvent = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(first.message, "the action e-stop is set");
        assert_eq!(first.source, "guard");
        let second: TraceEvent = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(second.message, "the action e-stop clear is requested");
    }

    #[test]
    fn an_audit_path_that_cannot_be_opened_is_an_error() {
        let dir = TempDir::new("unwritable-audit");
        // The log path is a directory: opening it as a file fails on every platform.
        let path = dir.join("audit.jsonl");
        fs::create_dir_all(&path).unwrap();
        let log = AuditLog::open(path);
        assert!(log.append(trace("refused")).is_err());
    }

    #[test]
    fn an_always_authorization_replaces_only_its_verb_and_survives_a_stop() {
        let dir = TempDir::new("authorize");
        let path = dir.join("policy.json");
        let mut policy = granted();
        policy.grants[0].verbs = vec!["click".into(), "type".into()];
        policy.budget.per_session = 2;
        PolicyStore::write(&path, &policy).unwrap();
        let (store, note) = PolicyStore::open(path.clone());
        assert!(note.is_none());

        store.set_grant(&authorized("click")).unwrap();
        // The live policy already includes the authorization, without waiting for a reload.
        let live = store.policy();
        assert_eq!(
            live.grants
                .iter()
                .filter(|grant| grant.verbs == ["click"])
                .count(),
            1
        );
        assert!(
            live.grants
                .iter()
                .any(|grant| grant.verbs == ["type"] && grant.budget.is_none())
        );

        // The e-stop write keeps the grant and its bounded budget.
        store.set_stopped(true).unwrap();
        let (reopened, note) = PolicyStore::open(path);
        assert!(note.is_none());
        assert!(reopened.policy().stopped);
        assert_eq!(reopened.policy().budget.per_session, 2);
        assert!(reopened.policy().grants.iter().any(|grant| {
            grant.verbs == ["click"] && grant.budget == authorized("click").budget
        }));
    }

    #[test]
    fn an_unbounded_authorization_is_refused_and_leaves_the_file_alone() {
        let dir = TempDir::new("unbounded");
        let path = dir.join("policy.json");
        PolicyStore::write(&path, &granted()).unwrap();
        let (store, note) = PolicyStore::open(path.clone());
        assert!(note.is_none());

        let mut grant = authorized("click");
        grant.budget = None;
        assert!(store.set_grant(&grant).is_err());
        grant.budget = Some(ActionBudget::default());
        assert!(store.set_grant(&grant).is_err());
        grant.budget = Some(ActionBudget {
            per_session: 3,
            per_hour: 15,
        });
        grant.verbs = vec![String::new()];
        assert!(store.set_grant(&grant).is_err());

        let (reopened, note) = PolicyStore::open(path);
        assert!(note.is_none());
        assert_eq!(reopened.policy(), granted());
    }

    #[test]
    fn a_revoke_removes_only_its_verbs_and_takes_effect_at_once() {
        let dir = TempDir::new("revoke");
        let path = dir.join("policy.json");
        let mut policy = granted();
        policy.grants[0].verbs = vec!["click".into(), "type".into()];
        PolicyStore::write(&path, &policy).unwrap();
        let (store, note) = PolicyStore::open(path.clone());
        assert!(note.is_none());

        store
            .revoke_grant("com.apple.TextEdit", &["click".into()], ActMode::Inline)
            .unwrap();
        // The live policy already reflects the revoke, and the file agrees.
        assert_eq!(store.policy().grants[0].verbs, ["type"]);
        let (reopened, note) = PolicyStore::open(path.clone());
        assert!(note.is_none());
        assert_eq!(reopened.policy().grants[0].verbs, ["type"]);

        // Revoking the last verb drops the grant; repeating the revoke is harmless.
        store
            .revoke_grant("com.apple.TextEdit", &["type".into()], ActMode::Inline)
            .unwrap();
        assert!(store.policy().grants.is_empty());
        store
            .revoke_grant("com.apple.TextEdit", &["type".into()], ActMode::Inline)
            .unwrap();
        let (reopened, note) = PolicyStore::open(path);
        assert!(note.is_none());
        assert!(reopened.policy().grants.is_empty());
    }

    #[test]
    fn a_revoke_that_leaves_only_blank_verbs_drops_the_grant() {
        let dir = TempDir::new("revoke-mixed");
        let path = dir.join("policy.json");
        let mut policy = granted();
        policy.grants[0].verbs = vec!["click".into(), String::new()];
        PolicyStore::write(&path, &policy).unwrap();
        let (store, note) = PolicyStore::open(path.clone());
        assert!(note.is_none());

        // The row lists only the usable verb, so the UI revokes `click`; the blank leftover must
        // not keep the grant alive as a verb-less row.
        store
            .revoke_grant("com.apple.TextEdit", &["click".into()], ActMode::Inline)
            .unwrap();
        assert!(store.policy().grants.is_empty());
        let (reopened, note) = PolicyStore::open(path);
        assert!(note.is_none());
        assert!(reopened.policy().grants.is_empty());
    }

    #[test]
    fn a_revoke_leaves_an_unselected_blank_grant_alone() {
        let dir = TempDir::new("revoke-blank-neighbour");
        let path = dir.join("policy.json");
        let mut hand = granted();
        let app = "com.apple.TextEdit";
        hand.grants = vec![
            ActionGrant {
                app: app.into(),
                verbs: vec!["click".into()],
                mode: Some(ActMode::Inline),
                budget: None,
            },
            ActionGrant {
                app: app.into(),
                verbs: vec![String::new()],
                mode: Some(ActMode::Inline),
                budget: None,
            },
        ];
        PolicyStore::write(&path, &hand).unwrap();
        let (store, note) = PolicyStore::open(path.clone());
        assert!(note.is_none());

        // The selected grant goes; the untouched blank row stays for its own row's revoke.
        store
            .revoke_grant(app, &["click".into()], ActMode::Inline)
            .unwrap();
        assert_eq!(store.policy().grants.len(), 1);
        assert!(
            store.policy().grants[0]
                .verbs
                .iter()
                .all(|verb| verb.trim().is_empty())
        );
        let (reopened, note) = PolicyStore::open(path);
        assert!(note.is_none());
        assert_eq!(reopened.policy().grants.len(), 1);
    }

    #[test]
    fn a_revoke_outside_the_grant_or_without_a_file_changes_nothing() {
        let dir = TempDir::new("revoke-noop");
        let path = dir.join("policy.json");
        PolicyStore::write(&path, &granted()).unwrap();
        let (store, note) = PolicyStore::open(path.clone());
        assert!(note.is_none());
        // Another mode is a different grant; revoking it leaves the inline grant alone and
        // reports that nothing changed.
        let changed = store
            .revoke_grant(
                "com.apple.TextEdit",
                &["invoke".into()],
                ActMode::Background,
            )
            .unwrap();
        assert!(!changed);
        assert_eq!(store.policy(), granted());

        // A hand-written grant with only a blank verb can still be withdrawn: an empty verb list
        // removes it, without touching the usable grant for the same app and mode.
        let mut hand = granted();
        hand.grants = vec![
            ActionGrant {
                app: "com.apple.TextEdit".into(),
                verbs: vec!["click".into()],
                mode: Some(ActMode::Inline),
                budget: None,
            },
            ActionGrant {
                app: "com.apple.TextEdit".into(),
                verbs: vec![String::new()],
                mode: Some(ActMode::Inline),
                budget: None,
            },
        ];
        PolicyStore::write(&path, &hand).unwrap();
        assert!(
            store
                .revoke_grant("com.apple.TextEdit", &[], ActMode::Inline)
                .unwrap()
        );
        assert_eq!(store.policy().grants.len(), 1);
        assert_eq!(store.policy().grants[0].verbs, ["click"]);
        assert!(
            store
                .revoke_grant("com.apple.TextEdit", &["click".into()], ActMode::Inline)
                .unwrap()
        );
        assert!(store.policy().grants.is_empty());
        let (reopened, note) = PolicyStore::open(path.clone());
        assert!(note.is_none());
        assert!(reopened.policy().grants.is_empty());

        // With no file there is nothing to revoke, and the revoke does not create one.
        let missing = TempDir::new("revoke-missing");
        let missing_path = missing.join("policy.json");
        let (store, note) = PolicyStore::open(missing_path.clone());
        assert!(note.is_none());
        assert!(
            !store
                .revoke_grant("com.apple.TextEdit", &["invoke".into()], ActMode::Inline)
                .unwrap()
        );
        assert!(!missing_path.exists());
        assert_eq!(store.policy(), ActionPolicy::default());
    }
}
