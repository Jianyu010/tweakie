//! Accessibility-node identity (P5): the opaque names a snapshot and its nodes are addressed by.
//!
//! A [`NodeRef`] is only meaningful inside the snapshot that produced it. P5 uses it for bounded
//! `desktop.read`; P6 will reuse the same reference as an `ActionTarget`, but must re-check the
//! snapshot before acting. Nothing here grants a capability.

use serde::{Deserialize, Serialize};

/// A platform-assigned node name inside one window. Opaque: shared code compares and echoes it,
/// never parses it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct NodeId(pub String);

/// One accessibility-tree read. A node reference from another snapshot is expired, even when the
/// two reads saw the same window.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SnapshotId(pub String);

/// One node inside one snapshot. Never meaningful across snapshots.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct NodeRef {
    pub snapshot: SnapshotId,
    pub node: NodeId,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_ref_serde_round_trips() {
        let reference = NodeRef {
            snapshot: SnapshotId("snapshot-1".into()),
            node: NodeId("uia:42.7".into()),
        };
        let json = serde_json::to_string(&reference).unwrap();
        assert_eq!(json, r#"{"snapshot":"snapshot-1","node":"uia:42.7"}"#);
        assert_eq!(serde_json::from_str::<NodeRef>(&json).unwrap(), reference);
    }

    #[test]
    fn different_snapshots_compare_different() {
        let node = NodeId("same".into());
        let one = NodeRef {
            snapshot: SnapshotId("one".into()),
            node: node.clone(),
        };
        let two = NodeRef {
            snapshot: SnapshotId("two".into()),
            node,
        };
        assert_ne!(one, two);
    }
}
