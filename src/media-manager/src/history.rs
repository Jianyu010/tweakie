use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// One finished question → answer exchange. Serialized like the Swift app's
/// `ConversationTurn`, so both read the same `history.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConversationTurn {
    pub question: String,
    pub answer: String,
    /// `ContextPacket::describe()` at ask time. Screenshots are not kept in history.
    pub context_description: String,
    #[serde(with = "iso8601")]
    pub asked_at: SystemTime,
}

impl ConversationTurn {
    pub fn new(question: impl Into<String>, answer: impl Into<String>, context: &str) -> Self {
        Self {
            question: question.into(),
            answer: answer.into(),
            context_description: context.to_owned(),
            asked_at: SystemTime::now(),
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
}

impl Default for Conversation {
    fn default() -> Self {
        Self {
            id: Uuid::new_v4(),
            turns: Vec::new(),
            allowed_apps: None,
        }
    }
}

impl Conversation {
    pub fn title(&self) -> &str {
        self.turns
            .first()
            .map_or("New conversation", |t| t.question.as_str())
    }

    pub fn updated_at(&self) -> Option<SystemTime> {
        self.turns.last().map(|t| t.asked_at)
    }
}

/// Past conversations, newest first, saved as JSON.
#[derive(Debug)]
pub struct ConversationStore {
    path: PathBuf,
    conversations: Vec<Conversation>,
}

impl ConversationStore {
    pub const MAX_CONVERSATIONS: usize = 100;

    /// Loads `path` if it exists and parses; otherwise starts empty.
    pub fn open(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let conversations = std::fs::read(&path)
            .ok()
            .and_then(|data| serde_json::from_slice(&data).ok())
            .unwrap_or_default();
        Self {
            path,
            conversations,
        }
    }

    /// `<data dir>/Tweakie/history.json`, the Swift app's location on macOS.
    pub fn default_path(data_dir: &Path) -> PathBuf {
        data_dir.join("Tweakie").join("history.json")
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn conversations(&self) -> &[Conversation] {
        &self.conversations
    }

    /// Inserts or replaces the conversation and moves it to the top. Empty ones are not kept.
    pub fn save(&mut self, conversation: &Conversation) -> std::io::Result<()> {
        self.conversations.retain(|c| c.id != conversation.id);
        if conversation.turns.is_empty() {
            return Ok(());
        }
        self.conversations.insert(0, conversation.clone());
        self.conversations.truncate(Self::MAX_CONVERSATIONS);
        self.write()
    }

    pub fn clear(&mut self) -> std::io::Result<()> {
        self.conversations.clear();
        self.write()
    }

    fn write(&self) -> std::io::Result<()> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let data = serde_json::to_vec(&self.conversations)?;
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, data)?;
        std::fs::rename(tmp, &self.path)
    }
}

/// `YYYY-MM-DDTHH:MM:SSZ`, Swift's `.iso8601` date strategy.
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
    use super::*;

    fn turn() -> ConversationTurn {
        ConversationTurn::new("What is this?", "A map of Paris.", "app: Preview")
    }

    fn temp_store_path() -> PathBuf {
        std::env::temp_dir()
            .join(format!("tweakie-tests-{}", Uuid::new_v4()))
            .join("history.json")
    }

    #[test]
    fn store_round_trips_newest_first() {
        let path = temp_store_path();
        let mut store = ConversationStore::open(&path);
        let mut first = Conversation {
            turns: vec![turn()],
            ..Default::default()
        };
        store.save(&first).unwrap();
        let second = Conversation {
            turns: vec![turn()],
            ..Default::default()
        };
        store.save(&second).unwrap();
        first.turns.push(ConversationTurn::new(
            "And this?",
            "The Seine.",
            "app: Preview",
        ));
        store.save(&first).unwrap();

        let reloaded = ConversationStore::open(&path);
        let ids: Vec<_> = reloaded.conversations().iter().map(|c| c.id).collect();
        assert_eq!(ids, [first.id, second.id]);
        assert_eq!(reloaded.conversations()[0].turns.len(), 2);
        assert_eq!(reloaded.conversations()[0].title(), "What is this?");
    }

    #[test]
    fn store_skips_empty_and_caps() {
        let mut store = ConversationStore::open(temp_store_path());
        store.save(&Conversation::default()).unwrap();
        assert!(store.conversations().is_empty());
        for _ in 0..ConversationStore::MAX_CONVERSATIONS + 5 {
            store
                .save(&Conversation {
                    turns: vec![turn()],
                    ..Default::default()
                })
                .unwrap();
        }
        assert_eq!(
            store.conversations().len(),
            ConversationStore::MAX_CONVERSATIONS
        );
        store.clear().unwrap();
        assert!(
            ConversationStore::open(store.path())
                .conversations()
                .is_empty()
        );
    }

    #[test]
    fn reads_swift_history_json() {
        let json = r#"[{"id":"E621E1F8-C36C-495A-93FC-0C247A3E6E5F","turns":[{"question":"q","answer":"a","contextDescription":"app: Notes","askedAt":"2026-05-01T10:20:30Z"}]}]"#;
        let parsed: Vec<Conversation> = serde_json::from_str(json).unwrap();
        assert_eq!(parsed[0].turns[0].context_description, "app: Notes");
        assert_eq!(parsed[0].allowed_apps, None);
        let back = serde_json::to_string(&parsed).unwrap();
        assert!(back.contains(r#""askedAt":"2026-05-01T10:20:30Z""#));
        assert!(back.contains(r#""contextDescription":"app: Notes""#));
    }
}
