//! Active chat reservations serialize writers for one chat. A branch slot is
//! also an identity token: invalidation detaches it, so a late completion can
//! never repopulate an edited or deleted branch. No lock spans an await.
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use openo1_core::{ContextManager, DEFAULT_COMPACTION_HIGH_WATER_BPS};
use openo1_protocol::ResponseItem;
use openo1_storage::ChatNode;

use super::{MAX_CHAT_HISTORY_TOKENS, chat_node_to_response_item, now_epoch_ms};

const MAX_CACHED_BRANCH_CONTEXTS: usize = 256;
pub(super) const KEEP_LAST_ITEMS: usize = 12;

struct Entry {
    last_touched_ms: u64,
    slot: Arc<BranchSlot>,
}

#[derive(Default)]
pub(super) struct BranchContextCache(Mutex<HashMap<(String, String), Entry>>);

impl BranchContextCache {
    pub(super) fn slot(&self, chat_id: &str, branch_id: &str) -> Arc<BranchSlot> {
        let key = (chat_id.to_owned(), branch_id.to_owned());
        let now = now_epoch_ms();
        let mut index = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = index.get_mut(&key) {
            entry.last_touched_ms = now;
            return Arc::clone(&entry.slot);
        }
        let evicted = if index.len() >= MAX_CACHED_BRANCH_CONTEXTS {
            let oldest = index
                .iter()
                .min_by_key(|(_, entry)| entry.last_touched_ms)
                .map(|(key, _)| key.clone());
            oldest.and_then(|key| index.remove(&key))
        } else {
            None
        };
        let slot = Arc::new(BranchSlot::default());
        index.insert(
            key,
            Entry {
                last_touched_ms: now,
                slot: Arc::clone(&slot),
            },
        );
        drop(index);
        // Destroy potentially thousands of items outside the shared index.
        drop(evicted);
        slot
    }

    pub(super) fn invalidate_chat(&self, chat_id: &str) {
        let removed: Vec<_> = {
            let mut index = self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            index.extract_if(|(cid, _), _| cid == chat_id).collect()
        };
        drop(removed);
    }
}

struct History {
    leaf: String,
    context: ContextManager,
}

#[derive(Default)]
pub(super) struct BranchSlot(Mutex<Option<History>>);

impl BranchSlot {
    /// A failed, cancelled or unpersisted generation leaves the slot cold.
    /// Its partially generated messages must never become the next prompt.
    pub(super) fn take_for_turn(&self, user: &ChatNode) -> Option<ContextManager> {
        let history = {
            let mut slot = self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let leaf = &slot.as_ref()?.leaf;
            if leaf != &user.id && user.parent_id.as_ref() != Some(leaf) {
                return None;
            }
            slot.take()?
        };
        let mut context = history.context;
        if history.leaf != user.id
            && let Some(item) = chat_node_to_response_item(user)
        {
            context.record_item(item);
        }
        Some(context)
    }

    pub(super) fn store(&self, leaf: String, context: ContextManager) {
        let previous = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .replace(History { leaf, context });
        drop(previous);
    }

    /// Reports need only the prompt view. Do not compact the authoritative
    /// history here: that would suppress Zone 1 refresh on the next chat turn.
    pub(super) fn report_prompt(&self, expected_leaf: Option<&str>) -> Option<Vec<ResponseItem>> {
        let leaf = expected_leaf?;
        let slot = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let history = slot.as_ref().filter(|history| history.leaf == leaf)?;
        let context = &history.context;
        let high_water =
            MAX_CHAT_HISTORY_TOKENS * usize::from(DEFAULT_COMPACTION_HIGH_WATER_BPS) / 10_000;
        if context.items().len() > KEEP_LAST_ITEMS && context.estimated_tokens() > high_water {
            // Only a report that might advance the compaction boundary needs
            // a private copy. Ordinary reports clone just the active suffix.
            let mut preview = context.clone();
            drop(slot);
            preview.compact_if_needed(MAX_CHAT_HISTORY_TOKENS, KEEP_LAST_ITEMS);
            return Some(preview.for_prompt());
        }
        Some(context.for_prompt())
    }

    pub(super) fn advance_report(&self, expected_parent: Option<&str>, node: &ChatNode) {
        let Some(parent) = expected_parent else {
            return;
        };
        let mut slot = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(history) = slot.as_mut().filter(|history| history.leaf == parent) {
            if let Some(item) = chat_node_to_response_item(node) {
                history.context.record_item(item);
            }
            history.leaf.clone_from(&node.id);
        }
    }
}

#[cfg(test)]
mod tests;
