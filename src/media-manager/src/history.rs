use std::path::{Path, PathBuf};
use std::time::SystemTime;

use contracts::{Issue, IssueKind, ModelMode};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::database::{Database, Schema, history_repo};

/// One finished question → answer exchange. Serialized like the Swift app's
/// `ConversationTurn`, so both read the same legacy `history.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConversationTurn {
    pub question: String,
    pub answer: String,
    /// `ContextPacket::describe()` at ask time. Screenshots are not kept in history.
    pub context_description: String,
    #[serde(with = "iso8601")]
    pub asked_at: SystemTime,
    /// Tool calls the turn's run executed, refusals included. `0` for legacy rows and turns
    /// answered without tools.
    #[serde(default)]
    pub tool_calls: u32,
}

impl ConversationTurn {
    pub fn new(question: impl Into<String>, answer: impl Into<String>, context: &str) -> Self {
        Self {
            question: question.into(),
            answer: answer.into(),
            context_description: context.to_owned(),
            asked_at: SystemTime::now(),
            tool_calls: 0,
        }
    }
}

/// A same-session conversation: follow-ups are sent with the earlier turns.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Conversation {
    pub id: Uuid,
    pub turns: Vec<ConversationTurn>,
    /// Stable app ids whose content may be replayed. `None` is legacy and is never resumed (#177).
    #[serde(default)]
    pub allowed_apps: Option<Vec<String>>,
    /// The answer mode this conversation was last set to. `None` is "never chosen" — a legacy
    /// row or JSON — and always replays as [`ModelMode::SingleTurn`], never as `AgentLoop`.
    #[serde(default)]
    pub mode: Option<ModelMode>,
}

impl Default for Conversation {
    fn default() -> Self {
        Self {
            id: Uuid::new_v4(),
            turns: Vec::new(),
            allowed_apps: None,
            mode: None,
        }
    }
}

impl Conversation {
    pub fn title(&self) -> &str {
        // A conversation opened by a proactive bubble starts with an assistant turn that has no
        // user question; the first real question is its title. With none yet, keep the fallback
        // rather than showing an empty row.
        self.turns
            .iter()
            .map(|t| t.question.trim())
            .find(|question| !question.is_empty())
            .unwrap_or("New conversation")
    }

    pub fn updated_at(&self) -> Option<SystemTime> {
        self.turns.last().map(|t| t.asked_at)
    }
}

/// What history search may narrow by. `limit` 0 means the store's default page.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConversationQuery {
    /// Full-text terms matched against question, answer, and context description.
    pub text: Option<String>,
    /// Only turns asked at or after this instant.
    pub since: Option<SystemTime>,
    /// Only turns asked at or before this instant.
    pub until: Option<SystemTime>,
    pub limit: usize,
}

/// What a privacy erasure removes from the history store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryErase {
    /// Every conversation and turn.
    All,
    /// Turns asked inside the closed interval; conversations left empty are removed too.
    TimeRange {
        since: SystemTime,
        until: SystemTime,
    },
    /// One conversation and all its turns.
    Conversation { id: Uuid },
}

/// What a history erasure removed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HistoryEraseReport {
    pub conversations: usize,
    pub turns: usize,
}

/// Past conversations, newest first, in `history.sqlite3` (RFC #207, ADR-0007). A sibling
/// legacy `history.json` is imported once and deleted after a verified import; all later writes
/// go to SQLite. Only text is stored — never pixels (Invariant 4).
#[derive(Debug)]
pub struct ConversationStore {
    db: Database,
    path: PathBuf,
    /// A sibling legacy `history.json` that could not be fully imported and is still on disk.
    /// An erasure removes it, so a restart cannot re-import rows the user asked to erase.
    legacy_path: Option<PathBuf>,
    conversations: Vec<Conversation>,
    /// What opening, importing, reloading, or clearing reported; kept so callers can surface it.
    issues: Vec<Issue>,
}

impl ConversationStore {
    pub const MAX_CONVERSATIONS: usize = 100;

    /// The default page a query without an explicit limit returns.
    const DEFAULT_QUERY_LIMIT: usize = 50;

    /// Opens the store at `path`, or a sibling SQLite path when `path` is a legacy `.json`
    /// name. Use [`Self::open_with_issues`] when the recovery and migration notes matter.
    pub fn open(path: impl Into<PathBuf>) -> Self {
        Self::open_with_issues(path).0
    }

    /// Opens the store and returns the `Issue`s from a migration, a corruption rebuild, or a
    /// newer schema.
    pub fn open_with_issues(path: impl Into<PathBuf>) -> (Self, Vec<Issue>) {
        let requested: PathBuf = path.into();
        let (db_path, legacy_path) = store_paths(&requested);
        let (db, mut issues) = Database::open(db_path.clone(), Schema::History);
        let mut store = Self {
            db,
            path: db_path,
            // A rejected rename left by an earlier erasure is still erased text, so it is
            // tracked across restarts even though it is never imported.
            legacy_path: legacy_path
                .filter(|legacy| legacy.exists() || rejected_legacy(legacy).exists()),
            conversations: Vec::new(),
            issues: Vec::new(),
        };
        if let Some(legacy) = store.legacy_path.clone().filter(|legacy| legacy.exists()) {
            issues.extend(store.import_legacy(&legacy));
        }
        issues.extend(store.reload());
        store.issues = issues.clone();
        (store, issues)
    }

    /// `<data dir>/Tweakie/history.sqlite3`, the Rust app's location.
    pub fn default_path(data_dir: &Path) -> PathBuf {
        data_dir.join("Tweakie").join("history.sqlite3")
    }

    /// Where the SQLite store lives (the legacy `.json` path is only read once).
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn conversations(&self) -> &[Conversation] {
        &self.conversations
    }

    /// What opening, importing, or reloading reported.
    pub fn issues(&self) -> &[Issue] {
        &self.issues
    }

    /// Inserts or replaces the conversation and moves it to the top. Empty ones are not kept.
    pub fn save(&mut self, conversation: &Conversation) -> std::io::Result<()> {
        self.db
            .with_writable_connection(|conn| {
                history_repo::save(conn, conversation, Self::MAX_CONVERSATIONS)
            })
            .map_err(io_error)?;
        // Only a checkpoint that actually ran may replace the outstanding note; a save below
        // the growth window must leave a reader-blocked warning in place.
        if let Some(issues) = self.db.checkpoint_if_due() {
            self.record_checkpoint(issues);
        }
        self.conversations
            .retain(|stored| stored.id != conversation.id);
        if !conversation.turns.is_empty() {
            self.conversations.insert(0, conversation.clone());
            self.conversations.truncate(Self::MAX_CONVERSATIONS);
        }
        Ok(())
    }

    /// Searches turns by keyword and/or time; returns the matching conversations and any
    /// unreadable rows the store skipped.
    pub fn search(&self, query: &ConversationQuery) -> (Vec<Conversation>, Vec<Issue>) {
        match self
            .db
            .with_connection(|conn| history_repo::search(conn, query, Self::DEFAULT_QUERY_LIMIT))
        {
            Ok((conversations, skipped, unknown_modes)) => {
                (conversations, read_issues(skipped, unknown_modes))
            }
            Err(issue) => (Vec::new(), vec![issue]),
        }
    }

    /// Runs a passive WAL checkpoint for a caller's periodic tick. A checkpoint a reader keeps
    /// from completing is returned as an `Issue` and retried on a later tick; writes also check
    /// the log size themselves. Erasure keeps its own `TRUNCATE` checkpoint and `VACUUM`, which
    /// this never replaces.
    pub fn checkpoint(&mut self) -> Vec<Issue> {
        let issues = self.db.checkpoint_passive();
        self.record_checkpoint(issues.clone());
        issues
    }

    /// Replaces the previous checkpoint note instead of accumulating one per write or tick: a
    /// long-held reader must not grow `issues()` without bound, and a later successful
    /// checkpoint withdraws the stale warning.
    fn record_checkpoint(&mut self, issues: Vec<Issue>) {
        self.issues
            .retain(|issue| !issue.message.contains("passive WAL checkpoint"));
        self.issues.extend(issues);
    }

    /// Removes what `target` names, then checkpoints and vacuums so erased text does not linger.
    /// A retained legacy `history.json` is removed too, because importing it on a later start
    /// would bring back the erased rows; erase-all removes it even when the store itself could
    /// not erase, since the user's intent is to leave no history text on disk.
    pub fn erase(&mut self, target: &HistoryErase) -> (HistoryEraseReport, Vec<Issue>) {
        let mut issues = Vec::new();
        let mut erased = false;
        let report = match self
            .db
            .with_writable_connection(|conn| history_repo::erase(conn, target))
        {
            Ok((conversations, turns)) => {
                erased = true;
                issues.extend(self.discard_legacy());
                HistoryEraseReport {
                    conversations,
                    turns,
                }
            }
            Err(issue) => {
                issues.push(issue);
                HistoryEraseReport::default()
            }
        };
        if !erased && matches!(target, HistoryErase::All) {
            issues.extend(self.discard_legacy());
        }
        let vacuum_issues = self.db.vacuum();
        if vacuum_issues.is_empty() {
            // The truncating checkpoint removed any frames an earlier passive checkpoint
            // could not, so its warning is stale.
            self.record_checkpoint(Vec::new());
        }
        issues.extend(vacuum_issues);
        issues.extend(self.reload());
        (report, issues)
    }

    /// Removes every conversation and turn.
    pub fn clear(&mut self) -> std::io::Result<()> {
        self.db
            .with_writable_connection(|conn| history_repo::clear(conn).map(|_| ()))
            .map_err(io_error)?;
        self.conversations.clear();
        let legacy_issues = self.discard_legacy();
        self.issues.extend(legacy_issues);
        let vacuum_issues = self.db.vacuum();
        if vacuum_issues.is_empty() {
            // As in `erase`, a completed truncate makes an earlier passive-checkpoint warning
            // stale.
            self.record_checkpoint(Vec::new());
        }
        self.issues.extend(vacuum_issues);
        Ok(())
    }

    fn reload(&mut self) -> Vec<Issue> {
        match self
            .db
            .with_connection(|conn| history_repo::load_all(conn, Self::MAX_CONVERSATIONS))
        {
            Ok((conversations, skipped, unknown_modes)) => {
                self.conversations = conversations;
                read_issues(skipped, unknown_modes)
            }
            Err(issue) => {
                self.conversations.clear();
                vec![issue]
            }
        }
    }

    /// Reads a legacy `history.json`, imports conversations missing from the store, verifies
    /// that the newest ones are readable, and only then removes the legacy file.
    fn import_legacy(&mut self, legacy: &Path) -> Vec<Issue> {
        let data = match std::fs::read(legacy) {
            Ok(data) => data,
            Err(error) => {
                return vec![Issue::new(
                    IssueKind::Failed,
                    format!("cannot read {}: {error}", legacy.display()),
                )];
            }
        };
        let (parsed, downgraded) = match parse_legacy_history(&data) {
            Ok(parsed) => parsed,
            Err(error) => {
                return vec![Issue::new(
                    IssueKind::Failed,
                    format!(
                        "{} is not a legacy history file ({error}); kept unchanged",
                        legacy.display()
                    ),
                )];
            }
        };
        // The file imported; the note leaves with the import. A downgraded mode is not a
        // failure to read the file.
        let mut issues = Vec::new();
        if downgraded > 0 {
            issues.push(Issue::new(
                IssueKind::Downgraded,
                format!(
                    "{downgraded} imported conversations have an unrecognised answer mode; \
                     they replay as single-turn answers"
                ),
            ));
        }
        let imported = match self.db.with_writable_connection(|conn| {
            history_repo::import_conversations(conn, &parsed, Self::MAX_CONVERSATIONS)
        }) {
            Ok(imported) => imported,
            Err(issue) => return vec![issue],
        };

        let mut expected: Vec<&Conversation> =
            parsed.iter().filter(|c| !c.turns.is_empty()).collect();
        expected.sort_by_key(|conversation| std::cmp::Reverse(conversation.updated_at()));
        expected.truncate(Self::MAX_CONVERSATIONS);
        let stored: std::collections::HashSet<String> = match self
            .db
            .with_connection(|conn| history_repo::ids(conn, Self::MAX_CONVERSATIONS))
        {
            Ok(ids) => ids.into_iter().collect(),
            Err(issue) => return vec![issue],
        };
        let missing = expected
            .iter()
            .filter(|conversation| !stored.contains(&conversation.id.to_string()))
            .count();
        if missing > 0 {
            return vec![Issue::new(
                IssueKind::Failed,
                format!(
                    "imported {imported} conversations from {} but {missing} are not readable; \
                     the legacy file was kept",
                    legacy.display()
                ),
            )];
        }
        match std::fs::remove_file(legacy) {
            Ok(()) => {
                if !rejected_legacy(legacy).exists() {
                    self.legacy_path = None;
                }
                issues
            }
            Err(error) => {
                issues.push(Issue::new(
                    IssueKind::Failed,
                    format!(
                        "imported {} but could not remove it: {error}",
                        legacy.display()
                    ),
                ));
                issues
            }
        }
    }

    /// Removes a retained legacy file and any earlier `history.json.rejected` rename after
    /// an erasure. A rejected file is still erased text, so it is retried on every erasure; if
    /// deletion fails, renaming the original out of the importer's path keeps it from
    /// resurrecting rows.
    fn discard_legacy(&mut self) -> Vec<Issue> {
        let Some(legacy) = self.legacy_path.clone() else {
            return Vec::new();
        };
        let rejected = rejected_legacy(&legacy);
        let mut issues = Vec::new();
        if rejected.exists()
            && let Err(error) = std::fs::remove_file(&rejected)
        {
            issues.push(Issue::new(
                IssueKind::Failed,
                format!("could not remove {}: {error}", rejected.display()),
            ));
        }
        if legacy.exists() {
            match std::fs::remove_file(&legacy) {
                Ok(()) => {}
                Err(error) => match std::fs::rename(&legacy, &rejected) {
                    Ok(()) => issues.push(Issue::new(
                        IssueKind::Failed,
                        format!(
                            "could not remove {} ({error}); renamed it to {} so it is not \
                             re-imported",
                            legacy.display(),
                            rejected.display()
                        ),
                    )),
                    Err(rename_error) => issues.push(Issue::new(
                        IssueKind::Failed,
                        format!(
                            "could not remove {} ({error}) nor rename it ({rename_error}); a \
                             later start may re-import erased history",
                            legacy.display()
                        ),
                    )),
                },
            }
        }
        if !legacy.exists() && !rejected.exists() {
            self.legacy_path = None;
        }
        issues
    }
}

/// The non-importable name an undeletable legacy file is renamed to; still erased text.
fn rejected_legacy(legacy: &Path) -> PathBuf {
    legacy.with_extension("json.rejected")
}

/// What reading the store reported: rows it skipped, and rows whose stored answer mode this
/// build does not recognise. The latter still load, as "never chosen" (single turn); they are
/// reported rather than guessed.
fn read_issues(skipped: usize, unknown_modes: usize) -> Vec<Issue> {
    let mut issues = Vec::new();
    if skipped > 0 {
        issues.push(Issue::new(
            IssueKind::Failed,
            format!("{skipped} stored conversations could not be read"),
        ));
    }
    if unknown_modes > 0 {
        issues.push(Issue::new(
            IssueKind::Downgraded,
            format!(
                "{unknown_modes} stored conversations have an unrecognised answer mode; they \
                 replay as single-turn answers"
            ),
        ));
    }
    issues
}

/// Parses a legacy/exported `history.json`, returning its conversations and how many carried an
/// answer mode this build does not recognise. An unknown mode is dropped to "never chosen"
/// before deserializing, so one newer build's name — or a hand-edited value that is not even a
/// string — cannot reject the whole file; the SQLite path downgrades it the same way (#446
/// review F3, F4).
fn parse_legacy_history(data: &[u8]) -> Result<(Vec<Conversation>, usize), serde_json::Error> {
    let mut value: serde_json::Value = serde_json::from_slice(data)?;
    let mut downgraded = 0;
    if let Some(rows) = value.as_array_mut() {
        for row in rows {
            let Some(object) = row.as_object_mut() else {
                continue;
            };
            let unknown = match object.get("mode") {
                // Absent and `null` both mean "never chosen".
                None | Some(serde_json::Value::Null) => false,
                Some(serde_json::Value::String(text)) => history_repo::parse_mode(text).is_none(),
                // A number, boolean, array or object is not a mode name this build can read.
                Some(_) => true,
            };
            if unknown {
                object.insert("mode".into(), serde_json::Value::Null);
                downgraded += 1;
            }
        }
    }
    let conversations = serde_json::from_value(value)?;
    Ok((conversations, downgraded))
}

/// Whether `path` names the SQLite store or a legacy JSON file; returns the store path and the
/// sibling legacy path to look for.
fn store_paths(path: &Path) -> (PathBuf, Option<PathBuf>) {
    if path.extension().and_then(|extension| extension.to_str()) == Some("json") {
        (path.with_extension("sqlite3"), Some(path.to_path_buf()))
    } else {
        (path.to_path_buf(), Some(path.with_extension("json")))
    }
}

fn io_error(issue: Issue) -> std::io::Error {
    std::io::Error::other(issue.message)
}

/// `YYYY-MM-DDTHH:MM:SSZ`, Swift's `.iso8601` date strategy for the legacy file.
mod iso8601 {
    use std::time::SystemTime;

    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    pub fn serialize<S: Serializer>(t: &SystemTime, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(&humantime::format_rfc3339_seconds(*t))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<SystemTime, D::Error> {
        let raw = String::deserialize(d)?;
        humantime::parse_rfc3339_weak(&raw).map_err(D::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use super::*;
    use crate::testutil::unique_temp_dir;

    const T0: SystemTime = SystemTime::UNIX_EPOCH;

    #[test]
    fn a_bubble_opening_turn_is_not_the_conversation_title() {
        let mut conversation = Conversation::default();
        conversation.turns.push(ConversationTurn::new(
            "",
            "The build looks flaky.",
            "app: Editor",
        ));
        assert_eq!(conversation.title(), "New conversation");
        conversation
            .turns
            .push(ConversationTurn::new("Why?", "A race.", "app: Editor"));
        assert_eq!(conversation.title(), "Why?");
    }

    fn turn(question: &str, answer: &str, asked_at: SystemTime) -> ConversationTurn {
        ConversationTurn {
            question: question.into(),
            answer: answer.into(),
            context_description: "app: Preview".into(),
            asked_at,
            tool_calls: 0,
        }
    }

    fn conversation(question: &str, asked_at: SystemTime) -> Conversation {
        Conversation {
            turns: vec![turn(question, "an answer", asked_at)],
            ..Default::default()
        }
    }

    fn temp_store_path(extension: &str) -> PathBuf {
        unique_temp_dir("history").join(format!("history.{extension}"))
    }

    fn corrupt_backups(dir: &Path) -> usize {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_name().to_string_lossy().contains(".corrupt-"))
            .count()
    }

    #[test]
    fn store_round_trips_newest_first() {
        let path = temp_store_path("sqlite3");
        let mut store = ConversationStore::open(&path);
        let mut first = conversation("What is this?", T0 + Duration::from_secs(1));
        store.save(&first).unwrap();
        let second = conversation("And this?", T0 + Duration::from_secs(2));
        store.save(&second).unwrap();
        first
            .turns
            .push(turn("And this?", "The Seine.", T0 + Duration::from_secs(3)));
        store.save(&first).unwrap();

        let reloaded = ConversationStore::open(&path);
        let ids: Vec<_> = reloaded.conversations().iter().map(|c| c.id).collect();
        assert_eq!(ids, [first.id, second.id]);
        assert_eq!(reloaded.conversations()[0].turns.len(), 2);
        assert_eq!(reloaded.conversations()[0].title(), "What is this?");
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn store_skips_empty_and_caps() {
        let path = temp_store_path("sqlite3");
        let mut store = ConversationStore::open(&path);
        store.save(&Conversation::default()).unwrap();
        assert!(store.conversations().is_empty());
        for n in 0..ConversationStore::MAX_CONVERSATIONS + 5 {
            store
                .save(&conversation(
                    &format!("question {n}"),
                    T0 + Duration::from_secs(n as u64),
                ))
                .unwrap();
        }
        assert_eq!(
            store.conversations().len(),
            ConversationStore::MAX_CONVERSATIONS
        );
        store.clear().unwrap();
        assert!(ConversationStore::open(&path).conversations().is_empty());
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn reads_swift_history_json() {
        let json = r#"[{"id":"E621E1F8-C36C-495A-93FC-0C247A3E6E5F","turns":[{"question":"q","answer":"a","contextDescription":"app: Notes","askedAt":"2026-05-01T10:20:30Z"}]}]"#;
        let parsed: Vec<Conversation> = serde_json::from_str(json).unwrap();
        assert_eq!(parsed[0].turns[0].context_description, "app: Notes");
        assert_eq!(
            parsed[0].turns[0].tool_calls, 0,
            "legacy rows have no count"
        );
        assert_eq!(parsed[0].allowed_apps, None);
        assert_eq!(parsed[0].mode, None, "a legacy JSON row is never chosen");
        let mut with_mode = parsed[0].clone();
        with_mode.mode = Some(ModelMode::AgentLoop);
        let json = serde_json::to_string(&with_mode).unwrap();
        assert!(json.contains(r#""mode":"agent-loop""#), "{json}");
        let back: Conversation = serde_json::from_str(&json).unwrap();
        assert_eq!(back.mode, Some(ModelMode::AgentLoop));
        let back = serde_json::to_string(&parsed).unwrap();
        assert!(back.contains(r#""askedAt":"2026-05-01T10:20:30Z""#));
        assert!(back.contains(r#""contextDescription":"app: Notes""#));
    }

    #[test]
    fn migrates_legacy_json_then_removes_it() {
        let dir = unique_temp_dir("history-migrate");
        let legacy = dir.join("history.json");
        let stored = conversation("Legacy question", T0 + Duration::from_secs(5));
        std::fs::write(
            &legacy,
            serde_json::to_vec(std::slice::from_ref(&stored)).unwrap(),
        )
        .unwrap();

        let (store, issues) = ConversationStore::open_with_issues(&legacy);

        assert!(issues.is_empty(), "{issues:?}");
        assert_eq!(store.conversations(), [stored]);
        assert!(!legacy.exists(), "the verified legacy file is removed");
        assert!(dir.join("history.sqlite3").exists());
        // A second open is served entirely by SQLite, with no legacy file to replay.
        let reopened = ConversationStore::open(&legacy);
        assert_eq!(reopened.conversations().len(), 1);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_legacy_file_with_an_unknown_mode_imports_and_downgrades_that_row() {
        let dir = unique_temp_dir("history-legacy-mode");
        let legacy = dir.join("history.json");
        let mut direct = conversation("known mode", T0 + Duration::from_secs(2));
        direct.mode = Some(ModelMode::SingleTurn);
        let newer = conversation("newer mode", T0 + Duration::from_secs(1));
        let edited = conversation("edited mode", T0);
        let mut json = serde_json::to_value([&direct, &newer, &edited]).unwrap();
        json[1]["mode"] = serde_json::json!("turbo");
        // A hand edit can leave a value that is not even a string; it is not a mode name either.
        json[2]["mode"] = serde_json::json!(7);
        std::fs::write(&legacy, serde_json::to_vec(&json).unwrap()).unwrap();

        let (store, issues) = ConversationStore::open_with_issues(&legacy);

        // One newer build's name, or a hand-edited value, does not reject the file: every row
        // imports, and the unknown modes replay as "never chosen" exactly as the SQLite path does.
        assert_eq!(store.conversations().len(), 3, "{issues:?}");
        let mode_of = |question: &str| {
            store
                .conversations()
                .iter()
                .find(|c| c.turns[0].question == question)
                .unwrap()
                .mode
        };
        assert_eq!(mode_of("known mode"), Some(ModelMode::SingleTurn));
        assert_eq!(mode_of("newer mode"), None);
        assert_eq!(mode_of("edited mode"), None);
        assert!(
            issues
                .iter()
                .any(|issue| issue.kind == IssueKind::Downgraded
                    && issue.message.contains("2 imported conversations")),
            "the downgraded rows are reported: {issues:?}"
        );
        assert!(!legacy.exists(), "a fully read file is still removed");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_malformed_legacy_file_is_kept_and_reported() {
        let dir = unique_temp_dir("history-bad-legacy");
        let legacy = dir.join("history.json");
        std::fs::write(&legacy, b"not json").unwrap();

        let (store, issues) = ConversationStore::open_with_issues(&legacy);

        assert!(store.conversations().is_empty());
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].kind, IssueKind::Failed);
        assert!(legacy.exists(), "an unreadable legacy file is not deleted");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn erasing_removes_a_retained_legacy_file_so_it_cannot_resurrect_rows() {
        let dir = unique_temp_dir("history-erase-legacy");
        let legacy = dir.join("history.json");
        std::fs::write(&legacy, b"not json").unwrap();
        let mut store = ConversationStore::open(&legacy);
        store
            .save(&conversation("current", T0 + Duration::from_secs(1)))
            .unwrap();

        let (report, issues) = store.erase(&HistoryErase::All);

        assert!(issues.is_empty(), "{issues:?}");
        assert_eq!(report.conversations, 1);
        assert!(
            !legacy.exists(),
            "an erasure removes the legacy file a restart would re-import"
        );
        assert!(
            ConversationStore::open(&legacy).conversations().is_empty(),
            "a restart does not bring erased rows back"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn searches_turns_and_filters_by_time() {
        let path = temp_store_path("sqlite3");
        let mut store = ConversationStore::open(&path);
        let paris = conversation("Where is the map of Paris?", T0 + Duration::from_secs(10));
        let code = conversation("Why does the compiler error?", T0 + Duration::from_secs(20));
        store.save(&paris).unwrap();
        store.save(&code).unwrap();

        let (found, issues) = store.search(&ConversationQuery {
            text: Some("Paris".into()),
            ..ConversationQuery::default()
        });
        assert!(issues.is_empty(), "{issues:?}");
        assert_eq!(found.iter().map(|c| c.id).collect::<Vec<_>>(), [paris.id]);

        let (found, _) = store.search(&ConversationQuery {
            text: Some("\"Paris\" OR".into()),
            ..ConversationQuery::default()
        });
        assert!(
            found.is_empty(),
            "FTS syntax in user text is quoted, not executed"
        );

        let (found, _) = store.search(&ConversationQuery {
            text: Some("compiler".into()),
            until: Some(T0 + Duration::from_secs(1)),
            ..ConversationQuery::default()
        });
        assert!(
            found.is_empty(),
            "the time window excludes the matching turn"
        );

        let (found, _) = store.search(&ConversationQuery {
            since: Some(T0 + Duration::from_secs(15)),
            ..ConversationQuery::default()
        });
        assert_eq!(found.iter().map(|c| c.id).collect::<Vec<_>>(), [code.id]);
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn erases_by_time_and_conversation() {
        let path = temp_store_path("sqlite3");
        let mut store = ConversationStore::open(&path);
        let early = conversation("early", T0 + Duration::from_secs(1));
        let late = conversation("late", T0 + Duration::from_secs(10));
        store.save(&early).unwrap();
        store.save(&late).unwrap();

        let (report, issues) = store.erase(&HistoryErase::TimeRange {
            since: T0,
            until: T0 + Duration::from_secs(5),
        });
        assert!(issues.is_empty(), "{issues:?}");
        assert_eq!(report.turns, 1);
        assert_eq!(
            store
                .conversations()
                .iter()
                .map(|c| c.id)
                .collect::<Vec<_>>(),
            [late.id]
        );

        let (report, _) = store.erase(&HistoryErase::Conversation { id: late.id });
        assert_eq!(report.conversations, 1);
        assert!(store.conversations().is_empty());
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn erase_all_removes_legacy_history_when_the_store_is_unavailable() {
        let dir = unique_temp_dir("history-erase-unavailable");
        let legacy = dir.join("history.json");
        std::fs::write(&legacy, b"not json").unwrap();
        // A directory at the store path is an unusable store, not physical damage.
        std::fs::create_dir_all(dir.join("history.sqlite3")).unwrap();

        let (mut store, issues) = ConversationStore::open_with_issues(&legacy);
        assert!(issues.iter().any(|issue| issue.kind == IssueKind::Failed));

        let (_, issues) = store.erase(&HistoryErase::All);

        assert!(issues.iter().any(|issue| issue.kind == IssueKind::Failed));
        assert!(
            !legacy.exists(),
            "erase-all removes legacy text even when the store cannot erase"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn erasing_removes_rejected_legacy_text() {
        let dir = unique_temp_dir("history-erase-rejected");
        let legacy = dir.join("history.json");
        std::fs::write(&legacy, b"not json").unwrap();
        std::fs::write(legacy.with_extension("json.rejected"), b"older raw text").unwrap();
        let mut store = ConversationStore::open(&legacy);
        store
            .save(&conversation("current", T0 + Duration::from_secs(1)))
            .unwrap();

        let (_, issues) = store.erase(&HistoryErase::All);

        assert!(issues.is_empty(), "{issues:?}");
        assert!(!legacy.exists());
        assert!(
            !legacy.with_extension("json.rejected").exists(),
            "an earlier rename is still erased text and is removed too"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn an_erasure_reports_a_checkpoint_blocked_by_a_reader() {
        let path = temp_store_path("sqlite3");
        let mut store = ConversationStore::open(&path);
        store
            .save(&conversation("to erase", T0 + Duration::from_secs(1)))
            .unwrap();
        // A second connection with an open read transaction keeps the WAL from truncating.
        let reader = rusqlite::Connection::open(&path).unwrap();
        reader
            .execute_batch("BEGIN; SELECT count(*) FROM conversations;")
            .unwrap();

        let (report, issues) = store.erase(&HistoryErase::All);

        assert_eq!(report.turns, 1, "the rows are deleted");
        assert!(
            issues
                .iter()
                .any(|issue| issue.message.contains("checkpoint is busy")),
            "a blocked checkpoint is reported, not hidden: {issues:?}"
        );
        reader.execute_batch("COMMIT;").unwrap();
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn a_write_burst_keeps_the_wal_bounded() {
        use crate::database::WAL_CHECKPOINT_THRESHOLD_BYTES;

        let path = temp_store_path("sqlite3");
        let mut store = ConversationStore::open(&path);
        let answer = "x".repeat(64 * 1024);
        for index in 0..96u64 {
            let conversation = Conversation {
                turns: vec![turn(
                    &format!("question {index}"),
                    &answer,
                    T0 + Duration::from_secs(index),
                )],
                ..Default::default()
            };
            store.save(&conversation).unwrap();
        }

        let wal = PathBuf::from(format!("{}-wal", path.display()));
        let size = std::fs::metadata(&wal).map_or(0, |metadata| metadata.len());
        assert!(
            size < 2 * WAL_CHECKPOINT_THRESHOLD_BYTES,
            "the automatic checkpoint bounds the log: {size} bytes"
        );
        assert!(
            !store
                .issues()
                .iter()
                .any(|issue| issue.message.contains("passive WAL checkpoint")),
            "an uncontended burst checkpoints cleanly: {:?}",
            store.issues()
        );
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn a_busy_passive_checkpoint_reports_and_retries() {
        let path = temp_store_path("sqlite3");
        let mut store = ConversationStore::open(&path);
        store
            .save(&conversation(
                "before the reader",
                T0 + Duration::from_secs(1),
            ))
            .unwrap();
        let reader = rusqlite::Connection::open(&path).unwrap();
        reader
            .execute_batch("BEGIN; SELECT count(*) FROM conversations;")
            .unwrap();
        // This frame is newer than the reader's snapshot, so a passive checkpoint cannot copy
        // it and must report the log as still busy.
        store
            .save(&conversation(
                "after the reader",
                T0 + Duration::from_secs(2),
            ))
            .unwrap();

        let issues = store.checkpoint();
        assert!(
            issues.iter().any(|issue| issue
                .message
                .contains("passive WAL checkpoint is incomplete")),
            "a checkpoint limited by a reader is reported: {issues:?}"
        );
        for _ in 0..3 {
            let _ = store.checkpoint();
        }
        assert_eq!(
            store
                .issues()
                .iter()
                .filter(|issue| issue.message.contains("passive WAL checkpoint"))
                .count(),
            1,
            "repeated blocked ticks keep one note, not one per tick"
        );
        // A save below the growth window runs no checkpoint, so it must not withdraw the note.
        store
            .save(&conversation("small write", T0 + Duration::from_secs(3)))
            .unwrap();
        assert!(
            store
                .issues()
                .iter()
                .any(|issue| issue.message.contains("passive WAL checkpoint")),
            "a save that runs no checkpoint keeps the outstanding warning"
        );

        reader.execute_batch("COMMIT;").unwrap();
        assert!(
            store.checkpoint().is_empty(),
            "the log is retried on the next tick"
        );
        assert!(
            !store
                .issues()
                .iter()
                .any(|issue| issue.message.contains("passive WAL checkpoint")),
            "a later success withdraws the stale warning"
        );
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn an_erasure_withdraws_a_stale_blocked_checkpoint_note() {
        let path = temp_store_path("sqlite3");
        let mut store = ConversationStore::open(&path);
        store
            .save(&conversation(
                "before the reader",
                T0 + Duration::from_secs(1),
            ))
            .unwrap();
        let reader = rusqlite::Connection::open(&path).unwrap();
        reader
            .execute_batch("BEGIN; SELECT count(*) FROM conversations;")
            .unwrap();
        store
            .save(&conversation(
                "after the reader",
                T0 + Duration::from_secs(2),
            ))
            .unwrap();
        let _ = store.checkpoint();
        assert!(
            store
                .issues()
                .iter()
                .any(|issue| issue.message.contains("passive WAL checkpoint")),
            "the blocked checkpoint is reported first"
        );

        reader.execute_batch("COMMIT;").unwrap();
        let (_, issues) = store.erase(&HistoryErase::All);

        assert!(issues.is_empty(), "{issues:?}");
        assert!(
            !store
                .issues()
                .iter()
                .any(|issue| issue.message.contains("passive WAL checkpoint")),
            "a completed truncate withdraws the stale warning"
        );
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn a_large_wal_does_not_checkpoint_on_every_later_write() {
        use std::sync::atomic::Ordering;

        let path = temp_store_path("sqlite3");
        let mut store = ConversationStore::open(&path);
        let answer = "x".repeat(64 * 1024);
        for index in 0..96u64 {
            let conversation = Conversation {
                turns: vec![turn(
                    &format!("question {index}"),
                    &answer,
                    T0 + Duration::from_secs(index),
                )],
                ..Default::default()
            };
            store.save(&conversation).unwrap();
        }
        let after_burst = store.db.checkpoint_runs.load(Ordering::Relaxed);
        assert!(after_burst >= 1, "the burst crossed the threshold");

        for index in 0..4u64 {
            let conversation = Conversation {
                turns: vec![turn(
                    &format!("small {index}"),
                    "an answer",
                    T0 + Duration::from_secs(200 + index),
                )],
                ..Default::default()
            };
            store.save(&conversation).unwrap();
        }

        assert_eq!(
            store.db.checkpoint_runs.load(Ordering::Relaxed),
            after_burst,
            "writes below the growth threshold reuse the existing window instead of \
             checkpointing every write"
        );
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn clear_reports_a_checkpoint_blocked_by_a_reader() {
        let path = temp_store_path("sqlite3");
        let mut store = ConversationStore::open(&path);
        store
            .save(&conversation("to clear", T0 + Duration::from_secs(1)))
            .unwrap();
        let reader = rusqlite::Connection::open(&path).unwrap();
        reader
            .execute_batch("BEGIN; SELECT count(*) FROM conversations;")
            .unwrap();

        store.clear().unwrap();

        assert!(store.conversations().is_empty());
        assert!(
            store
                .issues()
                .iter()
                .any(|issue| issue.message.contains("checkpoint is busy")),
            "clear keeps the blocked-checkpoint issue: {:?}",
            store.issues()
        );
        reader.execute_batch("COMMIT;").unwrap();
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn a_restart_still_erases_a_rejected_legacy_file() {
        let dir = unique_temp_dir("history-erase-rejected-restart");
        let legacy = dir.join("history.json");
        let rejected = legacy.with_extension("json.rejected");
        std::fs::write(&rejected, b"raw text from an earlier failed delete").unwrap();

        let mut store = ConversationStore::open(&legacy);
        store
            .save(&conversation("current", T0 + Duration::from_secs(1)))
            .unwrap();

        let (_, issues) = store.erase(&HistoryErase::All);

        assert!(issues.is_empty(), "{issues:?}");
        assert!(
            !rejected.exists(),
            "a rejected file is tracked across restarts and erased"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_time_window_matches_turns_not_only_the_newest_one() {
        let path = temp_store_path("sqlite3");
        let mut store = ConversationStore::open(&path);
        let mut threaded = conversation("first", T0 + Duration::from_secs(9));
        threaded
            .turns
            .push(turn("second", "answer", T0 + Duration::from_secs(11)));
        store.save(&threaded).unwrap();

        let (found, issues) = store.search(&ConversationQuery {
            since: Some(T0 + Duration::from_secs(8)),
            until: Some(T0 + Duration::from_secs(10)),
            ..ConversationQuery::default()
        });
        assert!(issues.is_empty(), "{issues:?}");
        assert_eq!(
            found.iter().map(|c| c.id).collect::<Vec<_>>(),
            [threaded.id],
            "the window matches the earlier turn without a keyword"
        );

        let (found, _) = store.search(&ConversationQuery {
            text: Some("first".into()),
            since: Some(T0 + Duration::from_secs(8)),
            until: Some(T0 + Duration::from_secs(10)),
            ..ConversationQuery::default()
        });
        assert_eq!(
            found.iter().map(|c| c.id).collect::<Vec<_>>(),
            [threaded.id],
            "the keyword branch uses the same window semantics"
        );
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn a_time_erase_recomputes_surviving_conversation_timestamps() {
        let path = temp_store_path("sqlite3");
        let mut store = ConversationStore::open(&path);
        let mut threaded = conversation("early", T0 + Duration::from_secs(9));
        threaded
            .turns
            .push(turn("late", "answer", T0 + Duration::from_secs(11)));
        store.save(&threaded).unwrap();
        let other = conversation("other", T0 + Duration::from_secs(10));
        store.save(&other).unwrap();

        let (report, issues) = store.erase(&HistoryErase::TimeRange {
            since: T0 + Duration::from_secs(11),
            until: T0 + Duration::from_secs(12),
        });

        assert!(issues.is_empty(), "{issues:?}");
        assert_eq!(report.turns, 1);
        assert_eq!(report.conversations, 0, "the conversation still has a turn");

        let reloaded = ConversationStore::open(&path);
        let stored = reloaded
            .conversations()
            .iter()
            .find(|conversation| conversation.id == threaded.id)
            .unwrap();
        assert_eq!(stored.turns.len(), 1);
        assert_eq!(
            stored.updated_at(),
            Some(T0 + Duration::from_secs(9)),
            "the erased turn no longer sets updated_at"
        );
        let (found, _) = store.search(&ConversationQuery {
            since: Some(T0 + Duration::from_secs(8)),
            until: Some(T0 + Duration::from_secs(9)),
            ..ConversationQuery::default()
        });
        assert_eq!(
            found.iter().map(|c| c.id).collect::<Vec<_>>(),
            [threaded.id]
        );
        assert_eq!(
            store.conversations()[0].id,
            other.id,
            "the survivor now sorts by its remaining turn"
        );
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn ordering_and_erasure_keep_millisecond_resolution() {
        let path = temp_store_path("sqlite3");
        let mut store = ConversationStore::open(&path);
        let early = conversation("early", T0 + Duration::from_millis(1_000));
        let late = conversation("late", T0 + Duration::from_millis(1_800));
        store.save(&early).unwrap();
        store.save(&late).unwrap();

        let reloaded = ConversationStore::open(&path);
        assert_eq!(
            reloaded.conversations()[0].id,
            late.id,
            "a turn 800 ms later still sorts first"
        );

        let (report, issues) = store.erase(&HistoryErase::TimeRange {
            since: T0,
            until: T0 + Duration::from_millis(1_500),
        });
        assert!(issues.is_empty(), "{issues:?}");
        assert_eq!(
            report.turns, 1,
            "only the turn inside the millisecond window"
        );
        assert_eq!(
            store
                .conversations()
                .iter()
                .map(|c| c.id)
                .collect::<Vec<_>>(),
            [late.id]
        );
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn an_unversioned_file_with_tables_is_left_untouched_not_rebuilt() {
        let path = temp_store_path("sqlite3");
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch("CREATE TABLE foreign_table(x INTEGER);")
                .unwrap();
        }
        let before = std::fs::read(&path).unwrap();

        let (mut store, issues) = ConversationStore::open_with_issues(&path);

        assert!(
            issues
                .iter()
                .any(|issue| issue.message.contains("left untouched")),
            "{issues:?}"
        );
        assert!(
            store.save(&conversation("denied", T0)).is_err(),
            "a file this build does not understand is never written"
        );
        assert_eq!(
            std::fs::read(&path).unwrap(),
            before,
            "the unsupported file was not rewritten"
        );
        assert_eq!(
            corrupt_backups(path.parent().unwrap()),
            0,
            "it was not moved aside as corrupt"
        );
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn a_row_with_an_unrepresentable_timestamp_is_skipped_not_fatal() {
        let path = temp_store_path("sqlite3");
        let mut store = ConversationStore::open(&path);
        store
            .save(&conversation("ok", T0 + Duration::from_secs(1)))
            .unwrap();
        drop(store);
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute("UPDATE turns SET asked_at = ?1", [i64::MAX])
                .unwrap();
        }

        let (store, issues) = ConversationStore::open_with_issues(&path);

        assert!(store.conversations().is_empty());
        assert!(
            issues
                .iter()
                .any(|issue| issue.message.contains("could not be read")),
            "{issues:?}"
        );
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn a_corrupt_store_is_backed_up_and_rebuilt() {
        let path = temp_store_path("sqlite3");
        std::fs::write(&path, b"not a sqlite database").unwrap();

        let (mut store, issues) = ConversationStore::open_with_issues(&path);

        assert!(issues.iter().any(|issue| issue.kind == IssueKind::Failed));
        assert!(store.conversations().is_empty());
        let backups: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().into_string().unwrap())
            .filter(|name| name.contains(".corrupt-"))
            .collect();
        assert_eq!(backups.len(), 1, "{backups:?}");
        let saved = conversation("after recovery", T0);
        store.save(&saved).unwrap();
        assert_eq!(store.conversations(), [saved]);
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn a_newer_schema_opens_read_only_with_an_issue() {
        let path = temp_store_path("sqlite3");
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.pragma_update(None, "user_version", 99i64).unwrap();
        }

        let (mut store, issues) = ConversationStore::open_with_issues(&path);

        assert!(
            issues.iter().any(|issue| issue.message.contains("newer")),
            "{issues:?}"
        );
        assert!(
            store.save(&conversation("denied", T0)).is_err(),
            "a newer schema is never overwritten"
        );
        assert_eq!(
            corrupt_backups(path.parent().unwrap()),
            0,
            "a newer schema is not treated as damage"
        );
        let version: i64 = rusqlite::Connection::open(&path)
            .unwrap()
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, 99, "the file is left as the newer build wrote it");
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    /// The history schema before #440, written exactly as v1 stored it, so the migration test
    /// does not depend on a current build's ability to reshape its own tables.
    const V1_HISTORY_SCHEMA: &str = "
        CREATE TABLE conversations (
            id           TEXT PRIMARY KEY NOT NULL,
            allowed_apps TEXT,
            created_at   INTEGER NOT NULL,
            updated_at   INTEGER NOT NULL
        );

        CREATE TABLE turns (
            turn_id             INTEGER PRIMARY KEY AUTOINCREMENT,
            conversation_id     TEXT NOT NULL
                                REFERENCES conversations(id) ON DELETE CASCADE,
            position            INTEGER NOT NULL,
            question            TEXT NOT NULL,
            answer              TEXT NOT NULL,
            context_description TEXT NOT NULL,
            asked_at            INTEGER NOT NULL,
            UNIQUE(conversation_id, position)
        );

        CREATE INDEX turns_by_time ON turns(asked_at);
        CREATE INDEX turns_by_conversation ON turns(conversation_id, position);

        CREATE VIRTUAL TABLE turns_fts USING fts5(
            question, answer, context_description,
            content='turns', content_rowid='turn_id', tokenize='unicode61'
        );

        CREATE TRIGGER turns_ai AFTER INSERT ON turns BEGIN
            INSERT INTO turns_fts(rowid, question, answer, context_description)
            VALUES (new.turn_id, new.question, new.answer, new.context_description);
        END;

        CREATE TRIGGER turns_ad AFTER DELETE ON turns BEGIN
            INSERT INTO turns_fts(turns_fts, rowid, question, answer, context_description)
            VALUES ('delete', old.turn_id, old.question, old.answer, old.context_description);
        END;

        CREATE TRIGGER turns_au AFTER UPDATE ON turns BEGIN
            INSERT INTO turns_fts(turns_fts, rowid, question, answer, context_description)
            VALUES ('delete', old.turn_id, old.question, old.answer, old.context_description);
            INSERT INTO turns_fts(rowid, question, answer, context_description)
            VALUES (new.turn_id, new.question, new.answer, new.context_description);
        END;
    ";

    #[test]
    fn a_v1_store_migrates_to_v2_with_rows_and_turns_intact() {
        let path = temp_store_path("sqlite3");
        let id = Uuid::new_v4().to_string();
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(V1_HISTORY_SCHEMA).unwrap();
            conn.execute(
                "INSERT INTO conversations (id, allowed_apps, created_at, updated_at)
                 VALUES (?1, NULL, 1000, 2000)",
                [&id],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO turns (conversation_id, position, question, answer,
                                    context_description, asked_at)
                 VALUES (?1, 0, 'asked before modes', 'an answer', 'app: Preview', 1000)",
                [&id],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO turns (conversation_id, position, question, answer,
                                    context_description, asked_at)
                 VALUES (?1, 1, 'and again', 'another answer', 'app: Preview', 2000)",
                [&id],
            )
            .unwrap();
            conn.pragma_update(None, "user_version", 1i64).unwrap();
        }

        let (mut store, issues) = ConversationStore::open_with_issues(&path);

        assert!(issues.is_empty(), "{issues:?}");
        let loaded = &store.conversations()[0];
        assert_eq!(
            loaded.turns.len(),
            2,
            "every v1 turn survives the migration"
        );
        assert_eq!(loaded.turns[0].question, "asked before modes");
        assert_eq!(loaded.mode, None, "a v1 row replays as never chosen");
        let conn = rusqlite::Connection::open(&path).unwrap();
        let version: i64 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, 3);
        let mode: Option<String> = conn
            .query_row(
                "SELECT mode FROM conversations WHERE id = ?1",
                [&id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(mode, None, "the added column starts empty");
        let counts: Vec<i64> = conn
            .prepare("SELECT tool_calls FROM turns ORDER BY position ASC")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(counts, [0, 0], "the tool-call column starts at zero");
        drop(conn);

        // The migrated store writes and reads the new column.
        let mut updated = loaded.clone();
        updated.mode = Some(ModelMode::AgentLoop);
        store.save(&updated).unwrap();
        drop(store);
        assert_eq!(
            ConversationStore::open(&path).conversations()[0].mode,
            Some(ModelMode::AgentLoop)
        );
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn a_v2_store_migrates_to_v3_and_round_trips_the_tool_call_count() {
        let path = temp_store_path("sqlite3");
        let id = Uuid::new_v4().to_string();
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(V1_HISTORY_SCHEMA).unwrap();
            conn.execute_batch("ALTER TABLE conversations ADD COLUMN mode TEXT;")
                .unwrap();
            conn.execute(
                "INSERT INTO conversations (id, allowed_apps, mode, created_at, updated_at)
                 VALUES (?1, NULL, 'agent-loop', 1000, 2000)",
                [&id],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO turns (conversation_id, position, question, answer,
                                    context_description, asked_at)
                 VALUES (?1, 0, 'asked at v2', 'an answer', 'app: Preview', 1000)",
                [&id],
            )
            .unwrap();
            conn.pragma_update(None, "user_version", 2i64).unwrap();
        }

        let (mut store, issues) = ConversationStore::open_with_issues(&path);

        assert!(issues.is_empty(), "{issues:?}");
        let loaded = &store.conversations()[0];
        assert_eq!(loaded.mode, Some(ModelMode::AgentLoop));
        assert_eq!(loaded.turns.len(), 1);
        assert_eq!(loaded.turns[0].question, "asked at v2");
        assert_eq!(loaded.turns[0].tool_calls, 0, "a v2 turn had no count");
        let mut updated = loaded.clone();
        updated.turns[0].tool_calls = 3;
        store.save(&updated).unwrap();
        drop(store);
        assert_eq!(
            ConversationStore::open(&path).conversations()[0].turns[0].tool_calls,
            3,
            "the migrated store writes and reads the new column"
        );
        let version: i64 = rusqlite::Connection::open(&path)
            .unwrap()
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, 3);
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn every_mode_round_trips_and_an_unknown_one_reads_back_as_never_chosen() {
        let path = temp_store_path("sqlite3");
        let mut store = ConversationStore::open(&path);
        let never = conversation("never chosen", T0 + Duration::from_secs(1));
        let mut direct = conversation("direct", T0 + Duration::from_secs(2));
        direct.mode = Some(ModelMode::SingleTurn);
        let mut stepwise = conversation("stepwise", T0 + Duration::from_secs(3));
        stepwise.mode = Some(ModelMode::AgentLoop);
        for stored in [&never, &direct, &stepwise] {
            store.save(stored).unwrap();
        }

        let reloaded = ConversationStore::open(&path);
        let modes: Vec<_> = reloaded.conversations().iter().map(|c| c.mode).collect();
        assert_eq!(
            modes,
            [
                Some(ModelMode::AgentLoop),
                Some(ModelMode::SingleTurn),
                None
            ],
            "each stored mode reads back unchanged"
        );
        drop(reloaded);

        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute(
                "UPDATE conversations SET mode = 'turbo' WHERE id = ?1",
                [never.id.to_string()],
            )
            .unwrap();
        }

        let (mut store, issues) = ConversationStore::open_with_issues(&path);

        let unknown = store
            .conversations()
            .iter()
            .find(|c| c.id == never.id)
            .cloned()
            .unwrap();
        assert_eq!(
            unknown.mode, None,
            "an unrecognised value is not guessed at"
        );
        assert!(
            issues
                .iter()
                .any(|issue| issue.kind == IssueKind::Downgraded
                    && issue.message.contains("unrecognised answer mode")),
            "the unknown row is reported: {issues:?}"
        );

        // Saving the conversation must not destroy a value this build does not understand:
        // `None` written over an unrecognised name preserves it, so a newer build's choice
        // survives a re-save by an older build.
        store.save(&unknown).unwrap();
        // A name this build reads can still be cleared: `None` written over it is a reset.
        let mut stepwise_now = store
            .conversations()
            .iter()
            .find(|c| c.id == stepwise.id)
            .cloned()
            .unwrap();
        assert_eq!(stepwise_now.mode, Some(ModelMode::AgentLoop));
        stepwise_now.mode = None;
        store.save(&stepwise_now).unwrap();
        drop(store);
        let conn = rusqlite::Connection::open(&path).unwrap();
        let raw_mode = |id: uuid::Uuid| -> Option<String> {
            conn.query_row(
                "SELECT mode FROM conversations WHERE id = ?1",
                [id.to_string()],
                |row| row.get(0),
            )
            .unwrap()
        };
        assert_eq!(
            raw_mode(never.id).as_deref(),
            Some("turbo"),
            "an unrecognised stored mode is preserved, not overwritten with NULL"
        );
        assert_eq!(
            raw_mode(stepwise.id),
            None,
            "a recognised stored mode can be cleared"
        );
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }
}
