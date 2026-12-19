//! Discovery, health, capabilities and desktop control.

use crate::api::Client;
use crate::api::discovery::{Endpoint, discover};
use crate::api::dto::{
    CapabilitiesResponse, DesktopLeaseResponse, EmergencyStopRequest, HealthResponse,
};
use crate::api::error::ApiError;

/// Everything a successful connect produces.
pub struct Connected {
    pub endpoint: Endpoint,
    pub client: Client,
    pub health: HealthResponse,
    pub capabilities: CapabilitiesResponse,
}

/// Discover the daemon, then read health and capabilities (FRONTEND_SPEC §4).
pub fn connect() -> Result<Connected, ApiError> {
    let endpoint = discover()?;
    let client = Client::new(endpoint.base_url.clone(), endpoint.token.clone());
    let health: HealthResponse = client.get("/v1/health", &[])?;
    let capabilities: CapabilitiesResponse = client.get("/v1/capabilities", &[])?;
    Ok(Connected {
        endpoint,
        client,
        health,
        capabilities,
    })
}

pub fn health(client: &Client) -> Result<HealthResponse, ApiError> {
    client.get("/v1/health", &[])
}

pub fn capabilities(client: &Client) -> Result<CapabilitiesResponse, ApiError> {
    client.get("/v1/capabilities", &[])
}

pub fn lease(client: &Client) -> Result<DesktopLeaseResponse, ApiError> {
    client.get("/v1/desktop/lease", &[])
}

/// Safety-critical: the caller must submit this immediately on trigger.
pub fn emergency_stop(
    client: &Client,
    req: &EmergencyStopRequest,
    idem: &str,
) -> Result<DesktopLeaseResponse, ApiError> {
    client.post_json("/v1/desktop/emergency-stop", &[], req, Some(idem))
}

/// Only offered after the user has completed a manual check.
pub fn reset_emergency_stop(client: &Client, expected_stop_id: &str) -> Result<DesktopLeaseResponse, ApiError> {
    client.post_json("/v1/desktop/emergency-stop/reset", &[],
        &crate::api::dto::ResetEmergencyStopRequest { expected_stop_id }, None)
}
