use std::collections::BTreeMap;
use std::future::Future;

use axum::extract::{Path, Request, State};
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::agent_identity::legacy::reject_legacy_identity;
use betterlite_core::agents::card::AgentCard;
use betterlite_core::agents::json::AgentJson;
use betterlite_core::agents::{AgentConfig, AgentResponse, PatchAgentRequest};
use betterlite_server_management::key_management::flow::DATABASE_MESSAGE;
use serde::de::DeserializeOwned;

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
use crate::agent_persistence::error::AgentPersistenceError;

const UNKNOWN_UPDATER: &str = "unknown";
const LOG_PREFIX: &str = "Error updating agent";

// LiteLLM's update_agent and patch_agent run these steps; the body type picks the record and the store call.
pub(crate) async fn update_agent<Body, Store, Reads, Urls, Registry, Features>(
    State(state): State<AgentWriteState<Store, Reads, Urls, Registry, Features>>,
    Path(agent_id): Path<String>,
    request: Request,
) -> Response
where
    Body: ExistingWriteBody + DeserializeOwned,
    Store: AgentWriteStore,
    Reads: AgentReads,
    Urls: ProxyUrls,
    Registry: AgentWriteRegistry,
    Features: AgentFeatureGate,
{
    write_existing::<Body, Store, Reads, Urls, Registry, Features>(
        &state,
        request,
        &agent_id,
        DATABASE_MESSAGE,
    )
    .await
}

// The stored row, the identity checks, the card merge, the write and the registry swap, in LiteLLM's order.
async fn write_existing<Body, Store, Reads, Urls, Registry, Features>(
    state: &AgentWriteState<Store, Reads, Urls, Registry, Features>,
    request: Request,
    agent_id: &str,
    database_detail: &'static str,
) -> Response
where
    Body: ExistingWriteBody + DeserializeOwned,
    Store: AgentWriteStore,
    Reads: AgentReads,
    Urls: ProxyUrls,
    Registry: AgentWriteRegistry,
    Features: AgentFeatureGate,
{
    let decoded = route_input::<Body, Store, Reads, Urls, Registry, Features>(
        state,
        request,
        database_detail,
    )
    .await;
    let Prepared { facts, body } = match decoded {
        Ok(prepared) => prepared,
        Err(response) => return response,
    };
    let existing = match load_existing(state.reads.as_ref(), agent_id).await {
        Ok(existing) => existing,
        Err(response) => return response,
    };
    let identity = match body.identity_request() {
        Ok(identity) => identity,
        Err(error) => return write_failure(error, LOG_PREFIX),
    };
    if let Err(response) =
        check_existing_agent(&state.identity, identity, body.legacy_identity(), &existing)
    {
        return response;
    }
    let updated_by = facts.user_id.as_deref().unwrap_or(UNKNOWN_UPDATER);
    let stored = match body.merge_card(state.urls.as_ref(), &facts, agent_id) {
        Ok(stored) => stored,
        Err(response) => return response,
    };
    let result = match stored
        .store(state.store.as_ref(), agent_id, updated_by)
        .await
    {
        Ok(result) => result,
        Err(error) => return write_failure(AgentWriteError::Persistence(error), LOG_PREFIX),
    };
    let registry = state.registry.as_ref();
    if let Err(error) = replace_registry_entry(registry, &existing, &result, agent_id) {
        return write_failure(error, LOG_PREFIX);
    }
    redacted_answer(&result, state.jwt, state.masker.as_ref(), LOG_PREFIX)
}

// AgentConfig replaces (PUT) and PatchAgentRequest patches (PATCH); everything else comes from the record.
pub(crate) trait ExistingWriteBody: Sized + Send {
    fn identity_request(&self) -> Result<IdentityRequest, AgentWriteError>;

    fn legacy_identity(&self) -> Option<&BTreeMap<String, AgentJson>>;

    fn merge_card<Urls: ProxyUrls>(
        self,
        urls: &Urls,
        facts: &RequestFacts,
        agent_id: &str,
    ) -> Result<Self, Response>;

    fn store<Store: AgentWriteStore>(
        &self,
        store: &Store,
        agent_id: &str,
        updated_by: &str,
    ) -> impl Future<Output = Result<AgentResponse, AgentPersistenceError>> + Send;
}

impl ExistingWriteBody for AgentConfig {
    fn identity_request(&self) -> Result<IdentityRequest, AgentWriteError> {
        identity_request_from_config(self)
    }

    fn legacy_identity(&self) -> Option<&BTreeMap<String, AgentJson>> {
        self.litellm_params.as_ref()
    }

    #[rustfmt::skip]
    fn merge_card<Urls: ProxyUrls>(mut self, urls: &Urls, facts: &RequestFacts, agent_id: &str) -> Result<Self, Response> {
        self.agent_card_params = merge_stored_card(urls, facts, agent_id, self.agent_card_params.as_ref(), &self.agent_name)?;
        Ok(self)
    }

    #[rustfmt::skip]
    fn store<Store: AgentWriteStore>(&self, store: &Store, agent_id: &str, updated_by: &str) -> impl Future<Output = Result<AgentResponse, AgentPersistenceError>> + Send {
        store.update_agent(agent_id, self, updated_by)
    }
}

impl ExistingWriteBody for PatchAgentRequest {
    fn identity_request(&self) -> Result<IdentityRequest, AgentWriteError> {
        identity_request_from_patch(self)
    }

    fn legacy_identity(&self) -> Option<&BTreeMap<String, AgentJson>> {
        self.litellm_params.as_ref()
    }

    #[rustfmt::skip]
    fn merge_card<Urls: ProxyUrls>(mut self, urls: &Urls, facts: &RequestFacts, agent_id: &str) -> Result<Self, Response> {
        let agent_name = self.agent_name.as_deref().unwrap_or("");
        self.agent_card_params = merge_stored_card(urls, facts, agent_id, self.agent_card_params.as_ref(), agent_name)?;
        Ok(self)
    }

    #[rustfmt::skip]
    fn store<Store: AgentWriteStore>(&self, store: &Store, agent_id: &str, updated_by: &str) -> impl Future<Output = Result<AgentResponse, AgentPersistenceError>> + Send {
        store.patch_agent(agent_id, self, updated_by)
    }
}

// A card on the request is merged and written back; without one the stored card stays as it is.
fn merge_stored_card<Urls: ProxyUrls>(
    urls: &Urls,
    facts: &RequestFacts,
    agent_id: &str,
    upstream: Option<&AgentCard>,
    agent_name: &str,
) -> Result<Option<AgentCard>, Response> {
    let Some(card) = upstream else {
        return Ok(None);
    };
    let proxy_base = urls.custom_url(&facts.request_base_url, &facts.root_path);
    match build_merged_agent_card(card, agent_id, &proxy_base, agent_name) {
        Ok(merged) => Ok(Some(merged)),
        Err(error) => Err(write_failure(error, LOG_PREFIX)),
    }
}

// The stored row, or the 404 both write routes answer before they check the identity request.
async fn load_existing<Reads: AgentReads>(
    reads: &Reads,
    agent_id: &str,
) -> Result<AgentResponse, Response> {
    let row = match reads.agent_row(agent_id).await {
        Ok(row) => row,
        Err(error) => return Err(write_failure(AgentWriteError::Read(error), LOG_PREFIX)),
    };
    let Some(existing) = row else {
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
