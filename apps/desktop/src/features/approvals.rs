//! Multi-client rehydratable approvals (API §9.3).

use crate::api::Client;
use crate::api::dto::{ApprovalResolution, ApprovalsListResponse, ResolveApprovalRequest};
use crate::api::error::ApiError;

/// The daemon only accepts `status=pending`; anything else is a 400.
pub fn list_pending(client: &Client) -> Result<ApprovalsListResponse, ApiError> {
    let response = client.get("/v1/approvals", &[("status", "pending".to_string())])?;
    validate_pending(response)
}

// Both bootstrap and recovery run this on the HTTP worker. Never expose two
// actions for one ID, or derive routing from the opaque worker scope.
fn validate_pending(
    mut response: ApprovalsListResponse,
) -> Result<ApprovalsListResponse, ApiError> {
    let mut ids = std::collections::HashSet::with_capacity(response.approvals.len());
    for row in &response.approvals {
        if row.approval_id.trim().is_empty() || !ids.insert(row.approval_id.as_str()) {
            return Err(ApiError::Decode("待审批项的标识为空或重复".into()));
        }
    }
    response.approvals.sort_by_key(|row| row.seq);
    Ok(response)
}

/// A 404 or 409 can reflect a cancelled or expired waiter. Resolve the card
/// by its exact identity and refresh the pending queue without retrying POST.
pub fn resolve(
    client: &Client,
    approval_id: &str,
    req: &ResolveApprovalRequest,
    idem: &str,
) -> Result<ApprovalResolution, ApiError> {
    client.post_json(
        &format!("/v1/approvals/{approval_id}/resolve"),
        &[],
        req,
        Some(idem),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn broker_order_and_worker_ownership_survive_sorting_but_duplicate_ids_fail() {
        let row = |id: &str, seq: u64| {
            json!({
                "seq": seq, "approval_id": id, "scope_id": format!("boost-worker:{id}"),
                "work_id": "work", "chat_id": "chat", "call_id": "duplicate-call-id",
                "tool_name": "tool", "reason": "", "summary": "", "created_at_ms": 0
            })
        };
        let queue =
            |id| serde_json::from_value(json!({"approvals":[row("b", 9),row(id, 3)]})).unwrap();
        let result = validate_pending(queue("a")).unwrap();
        assert_eq!(result.approvals[0].approval_id, "a");
        assert_eq!(result.approvals[0].scope_id, "boost-worker:a");
        assert_eq!(result.approvals[0].work_id.as_deref(), Some("work"));
        assert_eq!(result.approvals[0].chat_id.as_deref(), Some("chat"));
        assert!(validate_pending(queue("b")).is_err());
        assert!(validate_pending(queue(" ")).is_err());
    }
}
