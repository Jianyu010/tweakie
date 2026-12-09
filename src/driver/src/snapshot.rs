//! The one current accessibility-tree read and the node references that resolve against it (P5;
//! the P6 prep for `act`).
//!
//! A [`NodeRef`] is only meaningful inside the snapshot that produced it. [`SnapshotResolver`]
//! answers whether a reference still names exactly one stable node in the current snapshot, so
//! `desktop.read` today and P6's `ActionTarget::Node` later validate the same way. The store is
//! purely local state: nothing here touches the OS or grants a capability.

use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use contracts::{Issue, NodeId, NodeRef, SnapshotId};

use crate::{UiNode, WindowId};

/// One accessibility-tree read, cached until the next snapshot.
#[derive(Debug, Clone, PartialEq)]
pub struct UiSnapshot {
    pub id: SnapshotId,
    pub window: Option<WindowId>,
    pub pid: u32,
    pub started_at: Option<u64>,
    pub captured_at: SystemTime,
    pub root: UiNode,
    pub truncated: bool,
    pub issues: Vec<Issue>,
    /// The depth and node bounds the read used. An action walk applies the same bounds, so it
    /// visits exactly the nodes the snapshot labelled and cannot hand a stable id to a deeper
    /// duplicate the read never saw.
    pub max_depth: u32,
    pub max_nodes: u32,
}

impl UiSnapshot {
    /// The identity and window binding this snapshot was read under.
    pub fn target(&self) -> SnapshotTarget {
        SnapshotTarget {
            id: self.id.clone(),
            window: self.window,
            pid: self.pid,
            started_at: self.started_at,
        }
    }

    /// The first node whose platform identity is `id`. A resolved reference has exactly one
    /// stable match, so the first is the one.
    pub fn node(&self, id: &NodeId) -> Option<&UiNode> {
        fn find<'a>(node: &'a UiNode, id: &NodeId) -> Option<&'a UiNode> {
            if node.id.as_ref() == Some(id) {
                return Some(node);
            }
            node.children.iter().find_map(|child| find(child, id))
        }
        find(&self.root, id)
    }
}

/// The snapshot a resolved node belongs to, and the window binding it was read under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotTarget {
    pub id: SnapshotId,
    pub window: Option<WindowId>,
    pub pid: u32,
    pub started_at: Option<u64>,
}

/// Why a reference no longer names a current node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Expiry {
    /// No snapshot has been taken in this run.
    NoSnapshot,
    /// The reference belongs to an earlier snapshot that has since been replaced.
    AnotherSnapshot,
    /// The current snapshot holds no node with that identity.
    MissingNode,
}

/// One reference resolved against the current snapshot.
#[derive(Debug, Clone, PartialEq)]
pub enum NodeResolution {
    /// `node` is the one stable node `snapshot` holds under the reference's identity.
    Found {
        snapshot: Arc<UiSnapshot>,
        node: NodeId,
    },
    /// The reference cannot be used; the caller reports it and never maps by position.
    Expired(Expiry),
    /// The reference names no single stable node (a fallback identity or a duplicate).
    Ambiguous,
}

/// Resolves a node reference against the run's one current snapshot. A reader (`desktop.read`)
/// and P6's acting path share this port, so neither needs the runtime's own state.
pub trait SnapshotResolver: Send + Sync {
    fn resolve(&self, reference: &NodeRef) -> NodeResolution;
}

/// The one current snapshot of a run. A later read replaces the earlier one, so an older
/// reference expires instead of being mapped onto the new tree.
#[derive(Debug, Default)]
pub struct SnapshotStore {
    current: Mutex<Option<Arc<UiSnapshot>>>,
}

impl SnapshotStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Make `snapshot` the only resolvable read; any earlier snapshot expires.
    pub fn replace(&self, snapshot: UiSnapshot) {
        *self
            .current
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(Arc::new(snapshot));
    }

    /// The current read, if one exists. An `Arc` clone never copies the tree.
    pub fn current(&self) -> Option<Arc<UiSnapshot>> {
        self.current
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }
}

/// The write side of the one current snapshot. A read tool installs a snapshot; a scroll expires
/// the old references first and then installs the one renewal, so a failed re-read cannot leave
/// an unusable tree resolvable.
pub trait SnapshotPublisher: SnapshotResolver {
    /// Make `snapshot` the only resolvable read; any earlier snapshot expires.
    fn replace(&self, snapshot: UiSnapshot);

    /// Expire every reference without installing a read.
    fn expire(&self);
}

impl SnapshotPublisher for SnapshotStore {
    fn replace(&self, snapshot: UiSnapshot) {
        SnapshotStore::replace(self, snapshot);
    }

    fn expire(&self) {
        *self
            .current
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = None;
    }
}

impl SnapshotResolver for SnapshotStore {
    fn resolve(&self, reference: &NodeRef) -> NodeResolution {
        let Some(snapshot) = self.current() else {
            return NodeResolution::Expired(Expiry::NoSnapshot);
        };
        if snapshot.id != reference.snapshot {
            return NodeResolution::Expired(Expiry::AnotherSnapshot);
        }
        let matches = matching_nodes(&snapshot.root, &reference.node.0);
        match matches.as_slice() {
            [] => NodeResolution::Expired(Expiry::MissingNode),
            [node] if !node.id_is_fallback => NodeResolution::Found {
                snapshot,
                node: reference.node.clone(),
            },
            _ => NodeResolution::Ambiguous,
        }
    }
}

fn matching_nodes<'a>(root: &'a UiNode, id: &str) -> Vec<&'a UiNode> {
    let mut found = Vec::new();
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if node.id.as_ref().is_some_and(|own| own.0 == id) {
            found.push(node);
        }
        stack.extend(node.children.iter());
    }
    found
}

#[cfg(test)]
mod tests {
    use contracts::{NodeId, SnapshotId};

    use super::*;
    use crate::UiRole;

    fn node(role: UiRole, id: &str, fallback: bool) -> UiNode {
        UiNode {
            role,
            platform_role: "Test".into(),
            id: Some(NodeId(id.into())),
            id_is_fallback: fallback,
            enabled: true,
            ..UiNode::default()
        }
    }

    fn snapshot(id: &str) -> UiSnapshot {
        let mut root = node(UiRole::Window, "uia-rt:1.0", false);
        root.children = vec![
            node(UiRole::Button, "uia-rt:1.1", false),
            node(UiRole::StaticText, "position:r/1", true),
            node(UiRole::Button, "uia-rt:1.1", false),
        ];
        UiSnapshot {
            id: SnapshotId(id.into()),
            window: Some(WindowId(7)),
            pid: 42,
            started_at: Some(1_000),
            captured_at: SystemTime::UNIX_EPOCH,
            root,
            truncated: false,
            issues: Vec::new(),
            max_depth: 12,
            max_nodes: 2_000,
        }
    }

    fn reference(snapshot: &str, node: &str) -> NodeRef {
        NodeRef {
            snapshot: SnapshotId(snapshot.into()),
            node: NodeId(node.into()),
        }
    }

    #[test]
    fn a_stable_reference_resolves_inside_the_current_snapshot() {
        let store = SnapshotStore::new();
        store.replace(snapshot("s-1"));

        let NodeResolution::Found {
            snapshot: found,
            node,
        } = store.resolve(&reference("s-1", "uia-rt:1.0"))
        else {
            panic!("the root resolves");
        };
        assert_eq!(found.id, SnapshotId("s-1".into()));
        assert_eq!(found.target().window, Some(WindowId(7)));
        assert_eq!(found.target().pid, 42);
        assert_eq!(node, NodeId("uia-rt:1.0".into()));
        assert_eq!(
            found.node(&node).map(|node| node.role),
            Some(UiRole::Window)
        );
    }

    #[test]
    fn no_snapshot_or_an_older_one_expires() {
        let store = SnapshotStore::new();
        assert_eq!(
            store.resolve(&reference("s-1", "uia-rt:1.1")),
            NodeResolution::Expired(Expiry::NoSnapshot)
        );

        store.replace(snapshot("s-1"));
        store.replace(snapshot("s-2"));
        assert_eq!(
            store.resolve(&reference("s-1", "uia-rt:1.0")),
            NodeResolution::Expired(Expiry::AnotherSnapshot)
        );
        assert_eq!(
            store.resolve(&reference("s-2", "missing")),
            NodeResolution::Expired(Expiry::MissingNode)
        );
    }

    #[test]
    fn a_fallback_or_duplicate_identity_is_ambiguous() {
        let store = SnapshotStore::new();
        store.replace(snapshot("s-1"));
        assert_eq!(
            store.resolve(&reference("s-1", "position:r/1")),
            NodeResolution::Ambiguous
        );
        // The tree has the same stable id twice: never pick one by position.
        assert_eq!(
            store.resolve(&reference("s-1", "uia-rt:1.1")),
            NodeResolution::Ambiguous
        );
    }

    #[test]
    fn a_resolver_is_object_safe() {
        let resolver: Box<dyn SnapshotResolver> = Box::new(SnapshotStore::new());
        assert!(matches!(
            resolver.resolve(&reference("s-1", "n-1")),
            NodeResolution::Expired(Expiry::NoSnapshot)
        ));
    }

    #[test]
    fn expire_leaves_no_reference_resolvable() {
        let store = SnapshotStore::new();
        store.replace(snapshot("s-1"));
        SnapshotPublisher::expire(&store);
        assert!(store.current().is_none());
        assert_eq!(
            store.resolve(&reference("s-1", "uia-rt:1.0")),
            NodeResolution::Expired(Expiry::NoSnapshot)
        );
    }
}
