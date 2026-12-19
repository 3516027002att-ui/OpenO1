//! Model pool: providers and role bindings (API §4.4–4.5).

use crate::api::Client;
use crate::api::dto::{
    ModelBindingDeleteResponse, ModelBindingsResponse, ModelProviderDeleteResponse,
    ModelProviderResponse, ModelProvidersResponse, ProviderTestResult, PutModelBindingsRequest,
    SettingsResponse, UpsertModelProvider,
};
use crate::api::error::ApiError;
use crate::features::wire;

pub fn providers(
    client: &Client,
    kind: Option<&crate::api::dto::ModelProviderKind>,
) -> Result<ModelProvidersResponse, ApiError> {
    let query: Vec<(&str, String)> = kind.map(|k| vec![("kind", wire(k))]).unwrap_or_default();
    client.get("/v1/models/providers", &query)
}

/// Create or update. `api_key` is write-only: `None` keeps the stored key,
/// `Some("")` clears it. The response never echoes a key.
pub fn upsert_provider(
    client: &Client,
    req: &UpsertModelProvider,
) -> Result<ModelProviderResponse, ApiError> {
    client.post_json("/v1/models/providers", &[], req, None)
}

pub fn delete_provider(client: &Client, id: &str) -> Result<ModelProviderDeleteResponse, ApiError> {
    client.delete(&format!("/v1/models/providers/{id}"), &[])
}

pub fn test_provider(client: &Client, id: &str) -> Result<ProviderTestResult, ApiError> {
    client.post_empty(&format!("/v1/models/providers/{id}/test"), &[], None)
}

pub fn bindings(client: &Client) -> Result<ModelBindingsResponse, ApiError> {
    client.get("/v1/models/bindings", &[])
}

pub fn put_bindings(
    client: &Client,
    req: &PutModelBindingsRequest,
) -> Result<ModelBindingsResponse, ApiError> {
    client.put_json("/v1/models/bindings", &[], req)
}

pub fn delete_binding(client: &Client, role: &str) -> Result<ModelBindingDeleteResponse, ApiError> {
    client.delete(&format!("/v1/models/bindings/{role}"), &[])
}

/// Read-only. No desktop preference keys are approved for writing yet, so the
/// frontend never calls `PUT /v1/settings`.
pub fn settings(client: &Client) -> Result<SettingsResponse, ApiError> {
    client.get("/v1/settings", &[])
}
