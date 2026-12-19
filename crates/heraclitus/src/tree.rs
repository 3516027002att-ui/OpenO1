use std::collections::BTreeMap;
use std::collections::BTreeSet;

use serde::Deserialize;
use serde::Serialize;
use thiserror::Error;

use crate::types::now_epoch_ms;

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum ReasoningTreeError {
    #[error("reasoning node '{0}' already exists (silent overwrite forbidden)")]
    DuplicateNode(String),
    #[error("parent node '{0}' does not exist")]
    MissingParent(String),
    #[error("branch '{0}' does not exist")]
    MissingBranch(String),
    #[error("branch '{0}' already exists")]
    DuplicateBranch(String),
    #[error("cycle detected when attaching node '{node_id}' under parent '{parent_id}'")]
    CycleDetected { node_id: String, parent_id: String },
    #[error("cannot merge branch '{0}' into itself")]
    SelfMerge(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BranchStatus {
    Active,
    Merged,
    Archived,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReasoningNode {
    pub node_id: String,
    pub parent_id: Option<String>,
    pub branch_id: String,
    pub route_id: Option<String>,
    pub summary: String,
    #[serde(default)]
    pub evidence_ids: Vec<String>,
    #[serde(default)]
    pub failure_reason: Option<String>,
    pub created_at_ms: u64,
}

impl ReasoningNode {
    pub fn new(
        node_id: impl Into<String>,
        parent_id: Option<String>,
        branch_id: impl Into<String>,
        summary: impl Into<String>,
    ) -> Self {
        Self {
            node_id: node_id.into(),
            parent_id,
            branch_id: branch_id.into(),
            route_id: None,
            summary: summary.into(),
            evidence_ids: Vec::new(),
            failure_reason: None,
            created_at_ms: now_epoch_ms(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReasoningBranch {
    pub branch_id: String,
    pub goal: String,
    pub head_node_id: Option<String>,
    pub forked_from_node_id: Option<String>,
    pub status: BranchStatus,
    pub archive_reason: Option<String>,
    #[serde(default)]
    pub merged_from_branches: Vec<String>,
    pub summary: Option<String>,
}

/// Private Host-side Session / Reasoning Tree.
/// Strictly kept internal to runtime state; NEVER exposed directly in Client `EventMsg`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReasoningTree {
    nodes: BTreeMap<String, ReasoningNode>,
    branches: BTreeMap<String, ReasoningBranch>,
    active_branch_id: String,
}

/// Only the new nodes are staged. The single writer may publish workspace
/// changes while the chain is pending, but must not advance the tree.
pub(crate) struct PendingReasoningChain {
    nodes: BTreeMap<String, ReasoningNode>,
    head: Option<String>,
}

impl PendingReasoningChain {
    pub(crate) fn commit(self, tree: &mut ReasoningTree) {
        for (id, node) in self.nodes {
            debug_assert_eq!(node.branch_id, tree.active_branch_id);
            debug_assert!(!tree.nodes.contains_key(&id));
            tree.nodes.insert(id, node);
        }
        tree.branches
            .get_mut(&tree.active_branch_id)
            .expect("validated active reasoning branch")
            .head_node_id = self.head;
    }
}

impl ReasoningTree {
    pub fn new(root_branch_id: impl Into<String>, root_goal: impl Into<String>) -> Self {
        let root_branch_id = root_branch_id.into();
        let mut branches = BTreeMap::new();
        branches.insert(
            root_branch_id.clone(),
            ReasoningBranch {
                branch_id: root_branch_id.clone(),
                goal: root_goal.into(),
                head_node_id: None,
                forked_from_node_id: None,
                status: BranchStatus::Active,
                archive_reason: None,
                merged_from_branches: Vec::new(),
                summary: None,
            },
        );
        Self {
            nodes: BTreeMap::new(),
            branches,
            active_branch_id: root_branch_id,
        }
    }

    pub fn active_branch_id(&self) -> &str {
        &self.active_branch_id
    }

    pub fn branch(&self, branch_id: &str) -> Option<&ReasoningBranch> {
        self.branches.get(branch_id)
    }

    pub fn branches(&self) -> &BTreeMap<String, ReasoningBranch> {
        &self.branches
    }

    pub fn node(&self, node_id: &str) -> Option<&ReasoningNode> {
        self.nodes.get(node_id)
    }

    pub fn nodes(&self) -> &BTreeMap<String, ReasoningNode> {
        &self.nodes
    }

    /// Check the existing ancestry once for the entire group. New IDs must be
    /// fresh and each new node extends the previous one in dispatch order.
    pub(crate) fn prepare_active_chain<'a>(
        &self,
        route_id: &str,
        entries: impl IntoIterator<Item = (&'a str, String, &'a [String])>,
    ) -> Result<PendingReasoningChain, ReasoningTreeError> {
        let branch = self.active_branch_id();
        let mut head = self
            .branch(branch)
            .ok_or_else(|| ReasoningTreeError::MissingBranch(branch.into()))?
            .head_node_id
            .clone();
        let mut cursor = head.as_deref();
        let mut remaining = self.nodes.len();
        while let Some(id) = cursor {
            let node = self
                .node(id)
                .ok_or_else(|| ReasoningTreeError::MissingParent(id.into()))?;
            if remaining == 0 {
                return Err(ReasoningTreeError::CycleDetected {
                    node_id: id.into(),
                    parent_id: node.parent_id.clone().unwrap_or_default(),
                });
            }
            remaining -= 1;
            cursor = node.parent_id.as_deref();
        }
        let mut nodes = BTreeMap::new();
        for (id, summary, evidence_ids) in entries {
            if self.nodes.contains_key(id) || nodes.contains_key(id) {
                return Err(ReasoningTreeError::DuplicateNode(id.into()));
            }
            let mut node = ReasoningNode::new(id, head, branch, summary);
            node.route_id = Some(route_id.into());
            node.evidence_ids = evidence_ids.to_vec();
            head = Some(id.into());
            nodes.insert(id.to_string(), node);
        }
        Ok(PendingReasoningChain { nodes, head })
    }

    pub fn append_node(&mut self, node: ReasoningNode) -> Result<(), ReasoningTreeError> {
        if self.nodes.contains_key(&node.node_id) {
            return Err(ReasoningTreeError::DuplicateNode(node.node_id));
        }
        if !self.branches.contains_key(&node.branch_id) {
            return Err(ReasoningTreeError::MissingBranch(node.branch_id));
        }
        if let Some(ref pid) = node.parent_id {
            if !self.nodes.contains_key(pid) {
                return Err(ReasoningTreeError::MissingParent(pid.clone()));
            }
            if pid == &node.node_id || self.is_ancestor(&node.node_id, pid) {
                return Err(ReasoningTreeError::CycleDetected {
                    node_id: node.node_id,
                    parent_id: pid.clone(),
                });
            }
        }

        let node_id = node.node_id.clone();
        let branch_id = node.branch_id.clone();
        self.nodes.insert(node_id.clone(), node);
        if let Some(branch) = self.branches.get_mut(&branch_id) {
            branch.head_node_id = Some(node_id);
        }
        Ok(())
    }

    pub fn fork_from(
        &mut self,
        from_node_id: Option<String>,
        new_branch_id: impl Into<String>,
        goal: impl Into<String>,
    ) -> Result<(), ReasoningTreeError> {
        let new_branch_id = new_branch_id.into();
        if self.branches.contains_key(&new_branch_id) {
            return Err(ReasoningTreeError::DuplicateBranch(new_branch_id));
        }
        if let Some(ref nid) = from_node_id
            && !self.nodes.contains_key(nid)
        {
            return Err(ReasoningTreeError::MissingParent(nid.clone()));
        }
        self.branches.insert(
            new_branch_id.clone(),
            ReasoningBranch {
                branch_id: new_branch_id.clone(),
                goal: goal.into(),
                head_node_id: from_node_id.clone(),
                forked_from_node_id: from_node_id,
                status: BranchStatus::Active,
                archive_reason: None,
                merged_from_branches: Vec::new(),
                summary: None,
            },
        );
        self.active_branch_id = new_branch_id;
        Ok(())
    }

    pub fn switch_branch(&mut self, branch_id: &str) -> Result<(), ReasoningTreeError> {
        if !self.branches.contains_key(branch_id) {
            return Err(ReasoningTreeError::MissingBranch(branch_id.to_string()));
        }
        self.active_branch_id = branch_id.to_string();
        Ok(())
    }

    /// Archiving preserves full recoverability — never physically deletes nodes.
    pub fn archive_branch(
        &mut self,
        branch_id: &str,
        reason: impl Into<String>,
    ) -> Result<(), ReasoningTreeError> {
        let branch = self
            .branches
            .get_mut(branch_id)
            .ok_or_else(|| ReasoningTreeError::MissingBranch(branch_id.to_string()))?;
        branch.status = BranchStatus::Archived;
        branch.archive_reason = Some(reason.into());
        Ok(())
    }

    pub fn merge_branch(
        &mut self,
        source_branch_id: &str,
        target_branch_id: &str,
        merge_summary: impl Into<String>,
    ) -> Result<(), ReasoningTreeError> {
        if source_branch_id == target_branch_id {
            return Err(ReasoningTreeError::SelfMerge(source_branch_id.to_string()));
        }
        if !self.branches.contains_key(source_branch_id) {
            return Err(ReasoningTreeError::MissingBranch(
                source_branch_id.to_string(),
            ));
        }
        if !self.branches.contains_key(target_branch_id) {
            return Err(ReasoningTreeError::MissingBranch(
                target_branch_id.to_string(),
            ));
        }
        if let Some(src) = self.branches.get_mut(source_branch_id) {
            src.status = BranchStatus::Merged;
        }
        if let Some(dst) = self.branches.get_mut(target_branch_id) {
            dst.merged_from_branches.push(source_branch_id.to_string());
            dst.summary = Some(merge_summary.into());
        }
        Ok(())
    }

    pub fn lineage_from(&self, node_id: &str) -> Result<Vec<&ReasoningNode>, ReasoningTreeError> {
        let mut chain = Vec::new();
        let mut visited = BTreeSet::new();
        let mut cursor = Some(node_id);
        while let Some(id) = cursor {
            if !visited.insert(id) {
                return Err(ReasoningTreeError::CycleDetected {
                    node_id: id.to_string(),
                    parent_id: id.to_string(),
                });
            }
            let node = self
                .nodes
                .get(id)
                .ok_or_else(|| ReasoningTreeError::MissingParent(id.to_string()))?;
            chain.push(node);
            cursor = node.parent_id.as_deref();
        }
        chain.reverse();
        Ok(chain)
    }

    fn is_ancestor<'a>(&'a self, candidate_ancestor: &str, mut cursor: &'a str) -> bool {
        let mut visited = BTreeSet::new();
        while let Some(node) = self.nodes.get(cursor) {
            if !visited.insert(cursor) {
                break;
            }
            match &node.parent_id {
                Some(pid) if pid == candidate_ancestor => return true,
                Some(pid) => cursor = pid,
                None => break,
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn staged_chain_validates_ancestry_and_all_ids_before_advancing_the_head() {
        let mut tree = ReasoningTree::new("main", "task");
        tree.append_node(ReasoningNode::new("root", None, "main", "root"))
            .unwrap();
        let entry = |id| (id, String::new(), &[] as &[String]);
        for last in ["root", "new"] {
            assert!(matches!(
                tree.prepare_active_chain("route", [entry("new"), entry(last)]),
                Err(ReasoningTreeError::DuplicateNode(id)) if id == last
            ));
            assert_eq!(tree.nodes.len(), 1);
        }
        let chain = tree
            .prepare_active_chain("route", [entry("z"), entry("a")])
            .unwrap();
        assert_eq!(tree.nodes.len(), 1);
        chain.commit(&mut tree);
        assert_eq!(tree.branches["main"].head_node_id.as_deref(), Some("a"));
        assert_eq!(tree.nodes["a"].parent_id.as_deref(), Some("z"));
        assert_eq!(tree.nodes["z"].parent_id.as_deref(), Some("root"));
        tree.nodes.get_mut("root").unwrap().parent_id = Some("missing".into());
        assert!(matches!(
            tree.prepare_active_chain("route", [entry("b")]),
            Err(ReasoningTreeError::MissingParent(_))
        ));
        tree.nodes.get_mut("root").unwrap().parent_id = Some("z".into());
        assert!(matches!(
            tree.prepare_active_chain("route", [entry("b")]),
            Err(ReasoningTreeError::CycleDetected { .. })
        ));
    }

    #[test]
    fn reasoning_tree_forbids_overwrites_missing_parents_and_preserves_archived_branches() {
        let mut tree = ReasoningTree::new("main", "solve task");
        tree.append_node(ReasoningNode {
            node_id: "n1".into(),
            parent_id: None,
            branch_id: "main".into(),
            route_id: Some("r1".into()),
            summary: "step 1".into(),
            evidence_ids: vec![],
            failure_reason: None,
            created_at_ms: now_epoch_ms(),
        })
        .unwrap();
        assert_eq!(
            tree.append_node(ReasoningNode {
                node_id: "n1".into(),
                parent_id: None,
                branch_id: "main".into(),
                route_id: None,
                summary: "dup".into(),
                evidence_ids: vec![],
                failure_reason: None,
                created_at_ms: now_epoch_ms(),
            }),
            Err(ReasoningTreeError::DuplicateNode("n1".into()))
        );
        assert_eq!(
            tree.append_node(ReasoningNode {
                node_id: "n2".into(),
                parent_id: Some("missing".into()),
                branch_id: "main".into(),
                route_id: None,
                summary: "bad".into(),
                evidence_ids: vec![],
                failure_reason: None,
                created_at_ms: now_epoch_ms(),
            }),
            Err(ReasoningTreeError::MissingParent("missing".into()))
        );

        tree.fork_from(Some("n1".into()), "alt", "alternative hypothesis")
            .unwrap();
        tree.append_node(ReasoningNode {
            node_id: "n2".into(),
            parent_id: Some("n1".into()),
            branch_id: "alt".into(),
            route_id: Some("r2".into()),
            summary: "alt attempt failed".into(),
            evidence_ids: vec![],
            failure_reason: Some("test failed".into()),
            created_at_ms: now_epoch_ms(),
        })
        .unwrap();
        tree.archive_branch("alt", "rejected after test failure")
            .unwrap();
        assert_eq!(tree.branch("alt").unwrap().status, BranchStatus::Archived);
        // Node remains recoverable
        let lineage = tree.lineage_from("n2").unwrap();
        assert_eq!(lineage.len(), 2);
        assert_eq!(lineage[0].node_id, "n1");
        assert_eq!(lineage[1].node_id, "n2");
    }
}
