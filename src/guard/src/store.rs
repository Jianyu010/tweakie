//! The persisted side of Guard (data ownership: guard owns grants, budgets and the audit): a
//! JSON policy file and an append-only JSONL audit log under the app data directory. Both are
//! plain files, so this module uses only `std`; the caller supplies the paths.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use contracts::{ActionPolicy, Issue, IssueKind, TraceEvent};

use crate::api::{ActionPolicyPort, AuditPort};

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
    policy: Mutex<ActionPolicy>,
}

impl PolicyStore {
    pub fn open(path: PathBuf) -> (Self, Option<Issue>) {
        let (policy, note) = match fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice::<ActionPolicy>(&bytes) {
                Ok(policy) => (policy, None),
                Err(error) => (
                    ActionPolicy::default(),
                    Some(failed(
                        "the action policy file could not be read, so every action is refused",
                        error,
                    )),
                ),
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                (ActionPolicy::default(), None)
            }
            Err(error) => (
                ActionPolicy::default(),
                Some(failed(
                    "the action policy file could not be read, so every action is refused",
                    error,
                )),
            ),
        };
        (
            Self {
                path,
                policy: Mutex::new(policy),
            },
            note,
        )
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
    /// The live policy re-reads the file on every call, so a hand edit (a revoked grant, a
    /// tightened budget, `stopped: true`) takes effect on the next check without a restart. A
    /// missing file is default-deny, exactly as at startup, so deleting it revokes access
    /// immediately; a file that does not parse also fails closed. Any other read error keeps the
    /// last known policy, so a transient lock never flips a working policy.
    fn policy(&self) -> ActionPolicy {
        let mut cached = lock(&self.policy);
        let current = match fs::read(&self.path) {
            Ok(bytes) => serde_json::from_slice::<ActionPolicy>(&bytes).unwrap_or_default(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => ActionPolicy::default(),
            Err(_) => return cached.clone(),
        };
        *cached = current.clone();
        current
    }

    /// Only the e-stop flag is Guard's to write, so the file is re-read first: a policy the user
    /// hand-edited while Tweakie ran keeps its grants, budgets and irreversible list, and the
    /// write replaces the flag alone. A file deleted while Tweakie ran stays deleted-in-effect:
    /// the stop is written over the default-deny policy, never over the remembered grants, so
    /// deleting the file still revokes access. The in-memory value follows the file; a failed
    /// write leaves both unchanged, so the panel and the gate keep describing the policy that is
    /// stored.
    fn set_stopped(&self, stopped: bool) -> Result<(), Issue> {
        let mut cached = lock(&self.policy);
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
        *cached = stored;
        Ok(())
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
    use contracts::{ActMode, ActionGrant};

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
            }],
            ..ActionPolicy::default()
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
    }

    #[test]
    fn an_unreadable_policy_file_fails_closed_with_a_note() {
        let dir = TempDir::new("broken");
        let path = dir.join("policy.json");
        fs::write(&path, b"{ not json").unwrap();
        let (store, note) = PolicyStore::open(path);
        assert!(note.is_some());
        assert_eq!(store.policy(), ActionPolicy::default());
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
            path: path.clone(),
            policy: Mutex::new(ActionPolicy::default()),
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
}
