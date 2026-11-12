//! MediaManager contract (RFC #198, issue #192): how media and metadata cross the boundary
//! of `src/media-manager`. Pixels move as `MediaRef`s; only descriptors and metadata records
//! are ever serialized with content.

use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

use crate::Issue;

/// Stable identity of one media item, unique within the MediaManager instance.
pub type MediaId = String;

/// Where an item lives; the Memory variant is never written to disk (Invariants 4 & 6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MediaKind {
    Screenshot,
    Frame,
    CursorCrop,
    VideoClip,
    AudioClip,
    Artifact,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "where", rename_all = "kebab-case")]
pub enum MediaLocation {
    /// In-memory only and producer-relative: the bytes live in the process that stored them,
    /// reclaimed by TTL, GC or budget eviction, gone when that process exits.
    Memory,
    /// A user-approved persistent artifact on the filesystem.
    Filesystem { path: PathBuf, content_hash: String },
    /// A small value kept in the metadata store (never pixels).
    Database,
}

/// When an item expires; a live `LeaseId` holds an item past it (see `media-manager`'s GC).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TtlPolicy {
    pub created_at: SystemTime,
    pub duration: Duration,
}

impl TtlPolicy {
    pub fn expires_at(&self) -> SystemTime {
        self.created_at + self.duration
    }

    pub fn is_expired(&self, now: SystemTime) -> bool {
        now >= self.expires_at()
    }
}

/// A reader's hold on an item: `gc()` never evicts an item under a live lease.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseId(pub String);

/// The handle every other component carries: identity, kind, location, lifetime, size.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MediaRef {
    pub id: MediaId,
    pub kind: MediaKind,
    pub location: MediaLocation,
    pub ttl: Option<TtlPolicy>,
    pub size_bytes: u64,
    pub created_at: SystemTime,
    /// Why part of this item is missing (a crop outside the display, a denied app, …).
    #[serde(default)]
    pub issues: Vec<Issue>,
}

/// What `put_ephemeral` stores: strictly memory-resident media with a TTL.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EphemeralMediaDescriptor {
    pub media: MediaRef,
    /// The MediaManager keeps this many bytes budgeted for ephemeral items. The default put
    /// returns an issue over budget and never evicts a leased item; the manager may offer an
    /// explicit eviction policy that reclaims expired or inactive items first.
    pub budget_bytes: Option<u64>,
}

/// What `put_artifact` records: a persistent filesystem object plus its descriptor.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ArtifactDescriptor {
    pub media: MediaRef,
    pub path: PathBuf,
    pub content_hash: String,
    pub media_type: String,
}

/// What `append_metadata` writes: structured state without raw pixels or full text dumps.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MetadataRecord {
    pub id: String,
    pub session_id: String,
    pub kind: MetadataKind,
    pub recorded_at: SystemTime,
    /// The structured payload; schema per `kind`, small by construction.
    pub payload: serde_json::Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MetadataKind {
    /// One `ObservationEvent` (trigger, refs, issues — no pixels).
    Observation,
    /// A theme session's state transition (opened, resumed, closed, budgeted out).
    SessionTransition,
    /// How the user treated one bubble (shown, dismissed, acted on).
    BubbleFeedback,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn memory_ref() -> MediaRef {
        MediaRef {
            id: "m-1".into(),
            kind: MediaKind::Screenshot,
            location: MediaLocation::Memory,
            ttl: Some(TtlPolicy {
                created_at: SystemTime::UNIX_EPOCH,
                duration: Duration::from_secs(30),
            }),
            size_bytes: 123_456,
            created_at: SystemTime::UNIX_EPOCH,
            issues: vec![],
        }
    }

    #[test]
    fn media_ref_round_trips_with_location() {
        for location in [
            MediaLocation::Memory,
            MediaLocation::Filesystem {
                path: PathBuf::from("/tmp/a.png"),
                content_hash: "sha256:abc".into(),
            },
            MediaLocation::Database,
        ] {
            let mut media = memory_ref();
            media.location = location;
            let back: MediaRef =
                serde_json::from_str(&serde_json::to_string(&media).unwrap()).unwrap();
            assert_eq!(media, back);
        }
    }

    #[test]
    fn ttl_policy_expires_deterministically() {
        let ttl = TtlPolicy {
            created_at: SystemTime::UNIX_EPOCH,
            duration: Duration::from_secs(10),
        };
        assert!(!ttl.is_expired(SystemTime::UNIX_EPOCH + Duration::from_secs(9)));
        assert!(ttl.is_expired(SystemTime::UNIX_EPOCH + Duration::from_secs(10)));
        assert_eq!(
            ttl.expires_at(),
            SystemTime::UNIX_EPOCH + Duration::from_secs(10)
        );
    }

    #[test]
    fn descriptors_and_records_round_trip() {
        let ephemeral = EphemeralMediaDescriptor {
            media: memory_ref(),
            budget_bytes: Some(1_000_000),
        };
        let back: EphemeralMediaDescriptor =
            serde_json::from_str(&serde_json::to_string(&ephemeral).unwrap()).unwrap();
        assert_eq!(ephemeral, back);

        let artifact = ArtifactDescriptor {
            media: memory_ref(),
            path: PathBuf::from("/tmp/a.png"),
            content_hash: "sha256:abc".into(),
            media_type: "image/png".into(),
        };
        let back: ArtifactDescriptor =
            serde_json::from_str(&serde_json::to_string(&artifact).unwrap()).unwrap();
        assert_eq!(artifact, back);

        let record = MetadataRecord {
            id: "md-1".into(),
            session_id: "sess-1".into(),
            kind: MetadataKind::Observation,
            recorded_at: SystemTime::UNIX_EPOCH,
            payload: serde_json::json!({"trigger": "selection-stable"}),
        };
        let back: MetadataRecord =
            serde_json::from_str(&serde_json::to_string(&record).unwrap()).unwrap();
        assert_eq!(record, back);
    }

    #[test]
    fn lease_id_round_trips() {
        let lease = LeaseId("lease-1".into());
        let back: LeaseId = serde_json::from_str(&serde_json::to_string(&lease).unwrap()).unwrap();
        assert_eq!(lease, back);
    }
}
