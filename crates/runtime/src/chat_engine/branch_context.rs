//! Active chat reservations serialize writers for one chat. A branch slot is
//! also an identity token: invalidation detaches it, so a late completion can
//! never repopulate an edited or deleted branch. No lock spans an await.
use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};

use openo1_core::{ContextManager, DEFAULT_COMPACTION_HIGH_WATER_BPS, ModelClient};
use openo1_protocol::ResponseItem;
use openo1_storage::ChatNode;

use super::{MAX_CHAT_HISTORY_TOKENS, chat_node_to_response_item, now_epoch_ms};

const MAX_CACHED_BRANCH_CONTEXTS: usize = 256;
pub(super) const KEEP_LAST_ITEMS: usize = 12;

struct Entry {
    last_touched_ms: u64,
    // The pool creates a new client per provider, model and configuration
    // snapshot. A weak identity keeps neither credentials nor connections alive.
    client: Weak<dyn ModelClient>,
    model: String,
    slot: Arc<BranchSlot>,
}

#[derive(Default)]
pub(super) struct BranchContextCache(Mutex<HashMap<(String, String), Entry>>);

impl BranchContextCache {
    pub(super) fn slot(
        &self,
        chat_id: &str,
        branch_id: &str,
        client: &Arc<dyn ModelClient>,
        model: &str,
        tool_scope: &str,
    ) -> Arc<BranchSlot> {
        let key = (chat_id.to_owned(), branch_id.to_owned());
        let client = Arc::downgrade(client);
        let now = now_epoch_ms();
        let mut index = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = index.get_mut(&key)
            && entry.client.ptr_eq(&client)
            && entry.model == model
            && entry.slot.tool_scope == tool_scope
        {
            entry.last_touched_ms = now;
            return Arc::clone(&entry.slot);
        }
        // A client or grant change detaches the whole slot, including full
        // tool output. A late writer can only fill its own detached slot.
        let evicted = if let Some(old) = index.remove(&key) {
            Some(old)
        } else if index.len() >= MAX_CACHED_BRANCH_CONTEXTS {
            let oldest = index
                .iter()
                .min_by_key(|(_, entry)| entry.last_touched_ms)
                .map(|(key, _)| key.clone());
            oldest.and_then(|key| index.remove(&key))
        } else {
            None
        };
        let slot = Arc::new(BranchSlot {
            tool_scope: tool_scope.to_owned(),
            ..BranchSlot::default()
        });
        index.insert(
            key,
            Entry {
                last_touched_ms: now,
                client,
                model: model.to_owned(),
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

    pub(super) fn peek_active_stats(
        &self,
        chat_id: &str,
        branch_id: &str,
        expected_leaf: Option<&str>,
    ) -> Option<super::ChatContextStats> {
        let leaf = expected_leaf?;
        let index = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = index.get(&(chat_id.to_owned(), branch_id.to_owned()))?;
        let slot = entry.slot.history.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let history = slot.as_ref().filter(|h| h.leaf == leaf)?;
        let overhead = *entry
            .slot
            .last_overhead
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Some(super::ChatContextStats::from_context_with_overhead(
            &history.context,
            overhead,
        ))
    }

    /// Returns the existing warm slot for `(chat_id, branch_id)` without
    /// evicting or detaching it. Used when compacting without a model change.
    pub(super) fn existing_slot(&self, chat_id: &str, branch_id: &str) -> Option<Arc<BranchSlot>> {
        let index = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        index
            .get(&(chat_id.to_owned(), branch_id.to_owned()))
            .map(|entry| Arc::clone(&entry.slot))
    }
}

struct History {
    leaf: String,
    context: ContextManager,
}

#[derive(Default)]
pub(super) struct BranchSlot {
    history: Mutex<Option<History>>,
    last_overhead: Mutex<super::ContextOverheadTokens>,
    pub(super) tool_scope: String,
}

impl BranchSlot {
    pub(super) fn set_overhead(&self, overhead: super::ContextOverheadTokens) {
        *self
            .last_overhead
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = overhead;
    }
    /// A failed, cancelled or unpersisted generation leaves the slot cold.
    /// Its partially generated messages must never become the next prompt.
    pub(super) fn take_for_turn(&self, user: &ChatNode) -> Option<ContextManager> {
        let history = {
            let mut slot = self
                .history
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
            .history
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .replace(History { leaf, context });
        drop(previous);
    }

    pub(super) fn take_for_leaf(&self, expected_leaf: &str) -> Option<ContextManager> {
        let mut slot = self
            .history
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if slot.as_ref()?.leaf != expected_leaf {
            return None;
        }
        Some(slot.take()?.context)
    }

    /// Reports need only the prompt view. Do not compact the authoritative
    /// history here: that would suppress Zone 1 refresh on the next chat turn.
    pub(super) fn report_prompt(&self, expected_leaf: Option<&str>) -> Option<Vec<ResponseItem>> {
        let leaf = expected_leaf?;
        let slot = self
            .history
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
            return Some(preview.for_prompt_without_reasoning());
        }
        Some(context.for_prompt_without_reasoning())
    }

    pub(super) fn advance_report(&self, expected_parent: Option<&str>, node: &ChatNode) {
        let Some(parent) = expected_parent else {
            return;
        };
        let mut slot = self
            .history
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
