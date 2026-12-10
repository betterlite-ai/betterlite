use std::collections::BTreeMap;

use axum::extract::{Path, Request, State};
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::agent_identity::legacy::reject_legacy_identity;
use betterlite_core::agents::json::AgentJson;
use betterlite_core::agents::{AgentConfig, AgentResponse, PatchAgentRequest};
use betterlite_server_management::key_management::flow::DATABASE_MESSAGE;

use super::AgentWriteState;
use super::AgentWriteStore;
use super::ProxyUrls;
use super::card::build_merged_agent_card;
use super::error::AgentWriteError;
use super::error::write_failure;
use super::identity_request::identity_request_from_config;
use super::identity_request::identity_request_from_patch;
use super::registry::AgentWriteRegistry;
use super::response::redacted_answer;
use super::state::Prepared;
use super::state::RequestFacts;
use super::state::route_input;
use crate::agent_endpoints::agent_reads::AgentReads;
use crate::agent_endpoints::agent_reads::features::AgentFeatureGate;
use crate::agent_endpoints::identity_admin::error::IdentityAdminError;
use crate::agent_endpoints::identity_admin::issuers::IdentitySettings;
use crate::agent_endpoints::identity_admin::validate::IdentityRequest;
// ast-grep-ignore: no-long-names - B4781's request check keeps its published name
use crate::agent_endpoints::identity_admin::validate::validate_managed_identity_request;

const UNKNOWN_UPDATER: &str = "unknown";
const LOG_PREFIX: &str = "Error updating agent";

pub async fn update_agent<Store, Reads, Urls, Registry, Features>(
    State(state): State<AgentWriteState<Store, Reads, Urls, Registry, Features>>,
    Path(agent_id): Path<String>,
    request: Request,
) -> Response
where
    Store: AgentWriteStore,
    Reads: AgentReads,
    Urls: ProxyUrls,
    Registry: AgentWriteRegistry,
    Features: AgentFeatureGate,
{
    let decoded: Result<Prepared<AgentConfig>, Response> =
        route_input(&state, request, DATABASE_MESSAGE).await;
    let Prepared { facts, body: agent } = match decoded {
        Ok(prepared) => prepared,
        Err(response) => return response,
    };
    let existing = match load_existing(state.reads.as_ref(), &agent_id).await {
        Ok(existing) => existing,
        Err(response) => return response,
    };
    let identity = match identity_request_from_config(&agent) {
        Ok(identity) => identity,
        Err(error) => return write_failure(error, LOG_PREFIX),
    };
    let legacy = agent.litellm_params.as_ref();
    if let Err(response) = check_existing_agent(&state.identity, identity, legacy, &existing) {
        return response;
    }
    let updated_by = facts.user_id.as_deref().unwrap_or(UNKNOWN_UPDATER);
    let agent_to_update = match prepare_update(state.urls.as_ref(), agent, &facts, &agent_id) {
        Ok(agent) => agent,
        Err(response) => return response,
    };
    let result = match state
        .store
        .update_agent(&agent_id, &agent_to_update, updated_by)
        .await
    {
        Ok(result) => result,
        Err(error) => return write_failure(AgentWriteError::Persistence(error), LOG_PREFIX),
    };
    let registry = state.registry.as_ref();
    if let Err(error) = replace_registry_entry(registry, &existing, &result, &agent_id) {
        return write_failure(error, LOG_PREFIX);
    }
    redacted_answer(&result, state.jwt, state.masker.as_ref(), LOG_PREFIX)
}

pub async fn patch_agent<Store, Reads, Urls, Registry, Features>(
    State(state): State<AgentWriteState<Store, Reads, Urls, Registry, Features>>,
    Path(agent_id): Path<String>,
    request: Request,
) -> Response
where
    Store: AgentWriteStore,
    Reads: AgentReads,
    Urls: ProxyUrls,
    Registry: AgentWriteRegistry,
    Features: AgentFeatureGate,
{
    let decoded: Result<Prepared<PatchAgentRequest>, Response> =
        route_input(&state, request, DATABASE_MESSAGE).await;
    let Prepared { facts, body: patch } = match decoded {
        Ok(prepared) => prepared,
        Err(response) => return response,
    };
    let existing = match load_existing(state.reads.as_ref(), &agent_id).await {
        Ok(existing) => existing,
        Err(response) => return response,
    };
    let identity = match identity_request_from_patch(&patch) {
        Ok(identity) => identity,
        Err(error) => return write_failure(error, LOG_PREFIX),
    };
    let legacy = patch.litellm_params.as_ref();
    if let Err(response) = check_existing_agent(&state.identity, identity, legacy, &existing) {
        return response;
    }
    let updated_by = facts.user_id.as_deref().unwrap_or(UNKNOWN_UPDATER);
    let patch_to_store = match prepare_patch(state.urls.as_ref(), patch, &facts, &agent_id) {
        Ok(patch) => patch,
        Err(response) => return response,
    };
    let result = match state
        .store
        .patch_agent(&agent_id, &patch_to_store, updated_by)
        .await
    {
        Ok(result) => result,
        Err(error) => return write_failure(AgentWriteError::Persistence(error), LOG_PREFIX),
    };
    let registry = state.registry.as_ref();
    if let Err(error) = replace_registry_entry(registry, &existing, &result, &agent_id) {
        return write_failure(error, LOG_PREFIX);
    }
    redacted_answer(&result, state.jwt, state.masker.as_ref(), LOG_PREFIX)
}

// The stored row, or the 404 both write routes answer before they check the identity request.
async fn load_existing<Reads: AgentReads>(
    reads: &Reads,
    agent_id: &str,
) -> Result<AgentResponse, Response> {
    let existing = match reads.agent_row(agent_id).await {
        Ok(existing) => existing,
        Err(error) => return Err(write_failure(AgentWriteError::Read(error), LOG_PREFIX)),
    };
    let Some(existing) = existing else {
        let detail = format!("Agent with ID {agent_id} not found");
        return Err(AgentWriteError::NotFound { detail }.into_response());
    };
    Ok(existing)
}

// validate_managed_identity_request against the stored agent, then reject_legacy_identity.
fn check_existing_agent(
    settings: &IdentitySettings,
    identity: IdentityRequest,
    legacy: Option<&BTreeMap<String, AgentJson>>,
    existing: &AgentResponse,
) -> Result<(), Response> {
    // ast-grep-ignore: no-long-names - B4781's request check keeps its published name
    if let Err(error) = validate_managed_identity_request(&identity, Some(existing), settings) {
        return Err(error.into_response());
    }
    if let Err(error) = reject_legacy_identity(legacy) {
        return Err(IdentityAdminError::from(error).into_response());
    }
    Ok(())
}

// A PUT with a card is a re-registration and merges it; without one the store turns the replace into a patch.
fn prepare_update<Urls: ProxyUrls>(
    urls: &Urls,
    agent: AgentConfig,
    facts: &RequestFacts,
    agent_id: &str,
) -> Result<AgentConfig, Response> {
    let Some(card) = agent.agent_card_params.as_ref() else {
        return Ok(agent);
    };
    let proxy_base = urls.custom_url(&facts.request_base_url, &facts.root_path);
    let merged = match build_merged_agent_card(card, agent_id, &proxy_base, &agent.agent_name) {
        Ok(merged) => merged,
        Err(error) => return Err(write_failure(error, LOG_PREFIX)),
    };
    let mut configured = agent;
    configured.agent_card_params = Some(merged);
    Ok(configured)
}

// A PATCH without a card leaves the stored card alone; its own name is the fallback for the merged card's name.
fn prepare_patch<Urls: ProxyUrls>(
    urls: &Urls,
    patch: PatchAgentRequest,
    facts: &RequestFacts,
    agent_id: &str,
) -> Result<PatchAgentRequest, Response> {
    let Some(card) = patch.agent_card_params.as_ref() else {
        return Ok(patch);
    };
    let proxy_base = urls.custom_url(&facts.request_base_url, &facts.root_path);
    let agent_name = patch.agent_name.as_deref().unwrap_or("");
    let merged = match build_merged_agent_card(card, agent_id, &proxy_base, agent_name) {
        Ok(merged) => merged,
        Err(error) => return Err(write_failure(error, LOG_PREFIX)),
    };
    let mut configured = patch;
    configured.agent_card_params = Some(merged);
    Ok(configured)
}

// deregister in memory, register in memory: the old name leaves, even when the write renamed the agent.
fn replace_registry_entry<Registry: AgentWriteRegistry>(
    registry: &Registry,
    existing: &AgentResponse,
    result: &AgentResponse,
    agent_id: &str,
) -> Result<(), AgentWriteError> {
    registry.deregister_agent(&existing.agent_name);
    registry.register_agent(result)?;
    tracing::info!(
        "Successfully updated agent '{}' (ID: {}) in memory",
        existing.agent_name,
        agent_id
    );
    Ok(())
}

mod tests;
