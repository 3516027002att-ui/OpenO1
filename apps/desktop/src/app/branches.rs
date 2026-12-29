//! Build branch metadata once on the network worker. A linear conversation
//! keeps no per-node index: only nodes which share a parent need an entry.

use std::collections::{HashMap, HashSet, hash_map::Entry};
use std::ops::Deref;

use crate::api::dto::{ChatTreeNodeSummary, ChatTreeView, NodeVisibility};

#[derive(Debug, Clone, Default)]
pub(super) struct BranchIndex {
    // node id -> (group, own node). Groups store positions in the same tree
    // snapshot, so a wide fork needs linear space, not one list per sibling.
    by_node: HashMap<String, (usize, usize)>,
    groups: Vec<Vec<usize>>,
}

#[derive(Debug)]
pub struct IndexedTree {
    pub(super) tree: ChatTreeView,
    pub(super) index: BranchIndex,
}

impl Deref for IndexedTree {
    type Target = ChatTreeView;

    fn deref(&self) -> &Self::Target {
        &self.tree
    }
}

impl From<ChatTreeView> for IndexedTree {
    fn from(tree: ChatTreeView) -> Self {
        let mut index = BranchIndex::default();
        // The first child needs just a position. Allocate a group only when
        // its second child appears, keeping server order even for root forks.
        let mut parents = HashMap::with_capacity(tree.nodes.len());
        let mut seen = HashSet::new();
        for (i, node) in tree.nodes.iter().enumerate() {
            // The daemon includes hidden nodes in tree snapshots but activates
            // only visible nodes. A superseded edit is still switchable.
            if node.visibility != NodeVisibility::Visible { continue; }
            let (first, group) = match parents.entry(node.parent_id.as_deref()) {
                Entry::Vacant(entry) => {
                    entry.insert((i, None));
                    continue;
                }
                Entry::Occupied(entry) => entry.into_mut(),
            };
            let group = *group.get_or_insert_with(|| {
                let group = index.groups.len();
                let first_node = &tree.nodes[*first];
                index.groups.push(vec![*first]);
                index.by_node.insert(first_node.id.clone(), (group, *first));
                seen.insert((group, first_node.branch_id.as_str()));
                group
            });
            index.by_node.insert(node.id.clone(), (group, i));
            // Repeated nodes from one branch must not create duplicate
            // buttons (and therefore duplicate Rune element keys).
            if seen.insert((group, node.branch_id.as_str())) {
                index.groups[group].push(i);
            }
        }
        Self { tree, index }
    }
}

pub struct SiblingBranches<'a> {
    nodes: &'a [ChatTreeNodeSummary],
    group: &'a [usize],
    current: &'a str,
}

impl BranchIndex {
    pub(super) fn siblings<'a>(
        &'a self,
        tree: &'a ChatTreeView,
        node_id: &str,
    ) -> Option<SiblingBranches<'a>> {
        let &(group, own) = self.by_node.get(node_id)?;
        let group = &self.groups[group];
        (group.len() > 1).then(|| SiblingBranches {
            nodes: &tree.nodes,
            group,
            current: &tree.nodes[own].branch_id,
        })
    }
}

impl SiblingBranches<'_> {
    pub fn total(&self) -> usize {
        self.group.len()
    }

    pub fn alternatives(&self) -> impl Iterator<Item = &str> {
        self.group
            .iter()
            .map(|&i| self.nodes[i].branch_id.as_str())
            .filter(|&id| id != self.current)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::dto::{BranchRole, ChatRole};

    fn tree(rows: &[(&str, Option<&str>, &str)]) -> IndexedTree {
        ChatTreeView {
            chat_id: "c".into(),
            streaming_turn_id: None,
            streaming_turn_start_seq: None,
            branch_usage: None,
            context_stats: None,
            active_branch_id: "main".into(),
            active_leaf_node_id: None,
            branches: vec![],
            nodes: rows
                .iter()
                .enumerate()
                .map(|(i, &(id, parent, branch))| ChatTreeNodeSummary {
                    id: id.into(),
                    parent_id: parent.map(str::to_owned),
                    branch_id: branch.into(),
                    branch_role: BranchRole::Active,
                    visibility: NodeVisibility::Visible,
                    depth: 0,
                    seq: i as u64,
                    role: ChatRole::User,
                    preview_text: String::new(),
                    created_at_ms: 0,
                })
                .collect(),
        }
        .into()
    }

    #[test]
    fn interleaved_forks_keep_server_order_and_distinct_branch_keys() {
        let snapshot = tree(&[
            ("a", None, "main"),
            ("b", Some("a"), "main"),
            ("c", None, "other"),
            ("d", Some("a"), "right"),
            ("e", Some("b"), "main"),
            ("f", Some("a"), "left"),
            ("g", Some("a"), "right"),
        ]);
        let lookup = |id: &str| snapshot.index.siblings(&snapshot, id);
        for (id, expected) in [
            ("a", vec!["other"]),
            ("c", vec!["main"]),
            ("b", vec!["right", "left"]),
            ("g", vec!["main", "left"]),
            ("f", vec!["main", "right"]),
        ] {
            let group = lookup(id).unwrap();
            assert_eq!(group.total(), expected.len() + 1);
            assert_eq!(group.alternatives().collect::<Vec<_>>(), expected);
        }
        assert!(lookup("e").is_none());
        assert!(lookup("absent").is_none());
    }

    #[test]
    fn hidden_children_do_not_form_forks_but_visible_superseded_edits_do() {
        let mut raw = tree(&[
            ("hidden", None, "hidden"),
            ("current", None, "main"),
            ("old", None, "superseded"),
            ("gone", Some("current"), "removed"),
            ("child", Some("current"), "main"),
        ]).tree;
        raw.nodes[0].visibility = NodeVisibility::Reverted;
        raw.nodes[2].branch_role = BranchRole::Superseded;
        raw.nodes[3].visibility = NodeVisibility::Reverted;
        let snapshot = IndexedTree::from(raw);
        let lookup = |id: &str| snapshot.index.siblings(&snapshot, id);
        assert!(lookup("hidden").is_none() && lookup("gone").is_none());
        assert!(lookup("child").is_none());
        assert_eq!(lookup("current").unwrap().alternatives().collect::<Vec<_>>(), ["superseded"]);
        assert_eq!(lookup("old").unwrap().alternatives().collect::<Vec<_>>(), ["main"]);
        let mut restored = snapshot.tree;
        restored.nodes[3].visibility = NodeVisibility::Visible;
        let snapshot = IndexedTree::from(restored);
        let child = snapshot.index.siblings(&snapshot, "child").unwrap();
        assert_eq!(child.alternatives().collect::<Vec<_>>(), ["removed"]);
    }

    #[test]
    fn a_linear_history_retains_no_per_node_index() {
        let snapshot = tree(&[
            ("a", None, "main"),
            ("b", Some("a"), "main"),
            ("c", Some("b"), "main"),
        ]);
        assert!(snapshot.index.groups.is_empty() && snapshot.index.by_node.is_empty());
    }
}
