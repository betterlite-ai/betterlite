use axum::extract::{Request, State};
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::agent_identity::legacy::reject_legacy_identity;
use betterlite_core::agents::AgentConfig;
use betterlite_core::agents::AgentResponse;
use uuid::Uuid;

use super::AgentWriteStore;
use super::ProxyUrls;
use super::card::build_merged_agent_card;
use super::error::AgentWriteError;
use super::error::write_failure;
use super::identity_request::identity_request_from_config;
use super::registry::AgentWriteRegistry;
use super::response::redacted_answer;
use super::state::AgentWriteState;
use super::state::Prepared;
use super::state::RequestFacts;
use super::state::route_input;
use crate::agent_endpoints::agent_reads::AgentReads;
use crate::agent_endpoints::agent_reads::features::AgentFeatureGate;
use crate::agent_endpoints::identity_admin::error::IdentityAdminError;
// ast-grep-ignore: no-long-names - B4781's request check keeps its published name
use crate::agent_endpoints::identity_admin::validate::validate_managed_identity_request;

const NO_DATABASE: &str = "Prisma client not initialized";
const UNKNOWN_CREATOR: &str = "unknown";
const LOG_PREFIX: &str = "Error adding agent to db";

pub async fn create_agent<Store, Reads, Urls, Registry, Features>(
    State(state): State<AgentWriteState<Store, Reads, Urls, Registry, Features>>,
    request: Request,
) -> Response
where
    Store: AgentWriteStore,
    Reads: AgentReads,
    Urls: ProxyUrls,
    Registry: AgentWriteRegistry,
    Features: AgentFeatureGate,
{
    let decoded: Result<Prepared<AgentConfig>, Box<Response>> =
        route_input(&state, request, NO_DATABASE).await;
    let Prepared { facts, body: agent } = match decoded {
        Ok(prepared) => prepared,
        Err(response) => return *response,
    };
    if let Err(response) = check_new_agent(&state, &agent) {
        return *response;
    }
    let (agent_to_create, new_agent_id) = match prepare_create(&state, agent, &facts) {
        Ok(prepared) => prepared,
        Err(response) => return *response,
    };
    let created_by = facts.user_id.as_deref().unwrap_or(UNKNOWN_CREATOR);
    let result = match state
        .store
        .add_agent(&agent_to_create, created_by, new_agent_id.as_deref())
        .await
    {
        Ok(result) => result,
        Err(error) => return write_failure(AgentWriteError::Persistence(error), LOG_PREFIX),
    };
    register_in_memory(state.registry.as_ref(), &result);
    redacted_answer(&result, state.jwt, state.masker.as_ref(), LOG_PREFIX)
}

// validate_managed_identity_request, reject_legacy_identity and the registry name conflict, in LiteLLM's order.
fn check_new_agent<Store, Reads, Urls, Registry, Features>(
    state: &AgentWriteState<Store, Reads, Urls, Registry, Features>,
    agent: &AgentConfig,
) -> Result<(), Box<Response>>
where
    Store: AgentWriteStore,
    Reads: AgentReads,
    Urls: ProxyUrls,
    Registry: AgentWriteRegistry,
    Features: AgentFeatureGate,
{
    let identity = match identity_request_from_config(agent) {
        Ok(identity) => identity,
        Err(error) => return Err(Box::new(write_failure(error, LOG_PREFIX))),
    };
    // ast-grep-ignore: no-long-names - B4781's request check keeps its published name
    if let Err(error) = validate_managed_identity_request(&identity, None, &state.identity) {
        return Err(Box::new(error.into_response()));
    }
    if let Err(error) = reject_legacy_identity(agent.litellm_params.as_ref()) {
        return Err(Box::new(IdentityAdminError::from(error).into_response()));
    }
    if state
        .registry
        .get_agent_by_name(&agent.agent_name)
        .is_some()
    {
        let detail = format!("Agent with name {} already exists", agent.agent_name);
        return Err(Box::new(
            AgentWriteError::NameConflict { detail }.into_response(),
        ));
    }
    Ok(())
}

// The merged card needs a fresh id before the row exists; a request without a card is stored as it came.
fn prepare_create<Store, Reads, Urls, Registry, Features>(
    state: &AgentWriteState<Store, Reads, Urls, Registry, Features>,
    agent: AgentConfig,
    facts: &RequestFacts,
) -> Result<(AgentConfig, Option<String>), Box<Response>>
where
    Store: AgentWriteStore,
    Reads: AgentReads,
    Urls: ProxyUrls,
    Registry: AgentWriteRegistry,
    Features: AgentFeatureGate,
{
    let Some(card) = agent.agent_card_params.as_ref() else {
        return Ok((agent, None));
    };
    let proxy_base = state
        .urls
        .custom_url(&facts.request_base_url, &facts.root_path);
    let agent_id = Uuid::new_v4().to_string();
    let merged = match build_merged_agent_card(card, &agent_id, &proxy_base, &agent.agent_name) {
        Ok(merged) => merged,
        Err(error) => return Err(Box::new(write_failure(error, LOG_PREFIX))),
    };
    let mut configured = agent;
    configured.agent_card_params = Some(merged);
    Ok((configured, Some(agent_id)))
}

// A create whose in-memory registration raises still answers the stored agent, as LiteLLM's POST does.
fn register_in_memory<Registry>(registry: &Registry, result: &AgentResponse)
where
    Registry: AgentWriteRegistry,
{
    if let Err(error) = registry.register_agent(result) {
        tracing::warn!(
            "Failed to register agent '{}' (ID: {}) in memory: {error}",
            result.agent_name,
            result.agent_id
        );
    } else {
        tracing::info!(
            "Successfully registered agent '{}' (ID: {}) in memory",
            result.agent_name,
            result.agent_id
        );
    }
}

mod tests;
