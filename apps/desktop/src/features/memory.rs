//! Dual-track five-layer memory, mesh, thinking threads and Dream (API §8).

use serde_json::Value;

use crate::api::Client;
use crate::api::dto::{
    CreateMemory, DreamCancelResponse, DreamConfig, DreamConfigEnvelope, DreamConfigResponse,
    DreamRunsResponse, DreamTriggerRequest, DreamTriggerResponse, MemoriesResponse,
    MemoryDeleteResponse, MemoryLayer, MemoryMeshResponse, MemoryResponse, MemoryStatus,
    PatchThinkingThreadRequest, RecallRequest, RecallResponse, ThinkingThread,
    ThinkingThreadEntriesResponse, ThinkingThreadMergeResponse, ThinkingThreadResponse,
    ThinkingThreadsResponse, UpdateMemoryPatch,
};
use crate::api::error::ApiError;
use crate::features::wire;

pub fn memories(
    client: &Client,
    layer: Option<MemoryLayer>,
    status: Option<MemoryStatus>,
) -> Result<MemoriesResponse, ApiError> {
    let mut query: Vec<(&str, String)> = Vec::new();
    if let Some(l) = layer {
        query.push(("layer", wire(&l)));
    }
    if let Some(s) = status {
        query.push(("status", wire(&s)));
    }
    client.get("/v1/memories", &query)
}

pub fn create(client: &Client, req: &CreateMemory) -> Result<MemoryResponse, ApiError> {
    client.post_json("/v1/memories", &[], req, None)
}

/// Append-only CAS update; a `409 cas_conflict` must be shown, not retried.
pub fn update(
    client: &Client,
    id: &str,
    patch: &UpdateMemoryPatch,
) -> Result<MemoryResponse, ApiError> {
    client.merge_patch_json(&format!("/v1/memories/{id}"), &[], patch)
}

pub fn delete(
    client: &Client,
    id: &str,
    expected_version: u64,
) -> Result<MemoryDeleteResponse, ApiError> {
    client.delete(
        &format!("/v1/memories/{id}"),
        &[("expected_version", expected_version.to_string())],
    )
}

pub fn restore(client: &Client, id: &str) -> Result<MemoryResponse, ApiError> {
    client.post_empty(&format!("/v1/memories/{id}/restore"), &[], None)
}

pub fn recall(client: &Client, req: &RecallRequest) -> Result<RecallResponse, ApiError> {
    client.post_json("/v1/memories/recall", &[], req, None)
}

pub fn mesh(client: &Client) -> Result<MemoryMeshResponse, ApiError> {
    client.get("/v1/memory-mesh", &[])
}

pub fn threads(client: &Client) -> Result<ThinkingThreadsResponse, ApiError> {
    client.get("/v1/thinking-threads", &[])
}

pub fn thread_entries(
    client: &Client,
    thread_id: &str,
) -> Result<ThinkingThreadEntriesResponse, ApiError> {
    client.get(&format!("/v1/thinking-threads/{thread_id}/entries"), &[])
}

pub enum ThreadPatch {
    Updated(ThinkingThread),
    Merged(ThinkingThreadMergeResponse),
}

/// The route answers either `{ "thread": ... }` or a merge result.
pub fn patch_thread(
    client: &Client,
    id: &str,
    req: &PatchThinkingThreadRequest,
) -> Result<ThreadPatch, ApiError> {
    let value: Value = client.patch_json(&format!("/v1/thinking-threads/{id}"), &[], req)?;
    if value.get("merged").is_some() {
        let merged: ThinkingThreadMergeResponse = serde_json::from_value(value)
            .map_err(|e| ApiError::Decode(format!("合并响应解析失败：{e}")))?;
        Ok(ThreadPatch::Merged(merged))
    } else {
        let updated: ThinkingThreadResponse = serde_json::from_value(value)
            .map_err(|e| ApiError::Decode(format!("思考线响应解析失败：{e}")))?;
        Ok(ThreadPatch::Updated(updated.thread))
    }
}

pub fn dream_config(client: &Client) -> Result<DreamConfigResponse, ApiError> {
    client.get("/v1/dream/config", &[])
}

pub fn put_dream_config(
    client: &Client,
    config: &DreamConfig,
) -> Result<DreamConfigEnvelope, ApiError> {
    client.put_json("/v1/dream/config", &[], config)
}

pub fn trigger_dream(client: &Client, idem: &str) -> Result<DreamTriggerResponse, ApiError> {
    let body = DreamTriggerRequest {
        trigger_kind: Some(crate::api::dto::DreamTriggerKind::Manual),
    };
    client.post_json("/v1/dream/trigger", &[], &body, Some(idem))
}

pub fn cancel_dream(client: &Client) -> Result<DreamCancelResponse, ApiError> {
    client.post_empty("/v1/dream/cancel", &[], None)
}

pub fn dream_runs(client: &Client, limit: u32) -> Result<DreamRunsResponse, ApiError> {
    client.get("/v1/dream/runs", &[("limit", limit.to_string())])
}
