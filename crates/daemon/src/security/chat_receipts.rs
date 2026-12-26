//! A receipt belongs to one decoded Chat ID, independently of the URL,
//! query, node, branch and client key used to request it.
use super::*;
use axum::extract::{FromRequestParts, RawPathParams};
use axum::http::request::Parts;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;

#[derive(Debug, Default)]
struct Owner {
    id: OnceLock<String>,
    deleted: AtomicBool,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct ChatReceipt(Arc<Owner>);

impl ChatReceipt {
    pub(super) async fn for_request(parts: &mut Parts) -> Result<Option<Self>, ApiError> {
        let Some(path) = parts.extensions.get::<MatchedPath>() else {
            return Ok(None);
        };
        if path.as_str() == "/v1/chats" {
            // Only the leader runs the typed creation handler. Have it bind
            // the actual ID before inserting the chat, including generated IDs.
            let receipt = Self::default();
            parts.extensions.insert(receipt.clone());
            return Ok(Some(receipt));
        }
        if !path.as_str().starts_with("/v1/chats/{id}/") {
            return Ok(None);
        }
        let invalid = || ApiError::bad_request("invalid_path", "invalid chat id");
        let params = RawPathParams::from_request_parts(parts, &())
            .await
            .map_err(|_| invalid())?;
        let id = params
            .iter()
            .find(|(key, _)| *key == "id")
            .ok_or_else(invalid)?
            .1;
        let receipt = Self::default();
        receipt.bind(id);
        Ok(Some(receipt))
    }

    pub(crate) fn bind(&self, chat_id: &str) {
        self.0.id.get_or_init(|| chat_id.to_owned());
    }

    pub(super) fn deletion_error(&self) -> Option<ApiError> {
        self.0
            .deleted
            .load(Ordering::Acquire)
            .then(|| ApiError::not_found("chat", self.0.id.get().cloned().unwrap_or_default()))
    }
}

impl SecurityConfig {
    pub(crate) fn forget_chat_receipts(&self, chat_id: &str) {
        let mut inner = self
            .idempotency
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Only deletion scans the bounded table. Avoid a second index with
        // its own eviction lifetime and never parse or copy cached bodies.
        inner.entries.retain(|_, slot| {
            let owner = match slot {
                IdempotencySlot::InFlight { chat, .. } => chat.as_ref(),
                IdempotencySlot::Completed { response, .. } => response.chat.as_ref(),
            };
            if let Some(receipt) = owner
                && receipt.0.id.get().is_some_and(|id| id == chat_id)
            {
                // Existing followers may already hold a cloned receipt. The
                // generation check in finish rejects any late leader as well.
                receipt.0.deleted.store(true, Ordering::Release);
                return false;
            }
            true
        });
        // The queue retains exact paths, queries and keys. Release those too.
        IdempotencyStore::compact_order_locked(&mut inner);
    }
}
