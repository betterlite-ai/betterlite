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

use super::AgentWriteStore;
use super::ProxyUrls;
use super::card::build_merged_agent_card;
use super::error::AgentWriteError;
use super::error::write_failure;
use super::identity_request::identity_request_from_config;
use super::identity_request::identity_request_from_patch;
use super::registry::AgentWriteRegistry;
use super::response::redacted_answer;
use super::state::AgentWriteState;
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
    write_existing::<Body, Store, Reads, Urls, Registry, Features>(&state, request, &agent_id).await
}

// The request body and the stored row, read before any check runs.
async fn read_existing<Body, Store, Reads, Urls, Registry, Features>(
    state: &AgentWriteState<Store, Reads, Urls, Registry, Features>,
    request: Request,
    agent_id: &str,
) -> Result<(Prepared<Body>, AgentResponse), Box<Response>>
where
    Body: ExistingWriteBody + DeserializeOwned,
    Store: AgentWriteStore,
    Reads: AgentReads,
    Urls: ProxyUrls,
    Registry: AgentWriteRegistry,
    Features: AgentFeatureGate,
{
    let prepared = route_input::<Body, Store, Reads, Urls, Registry, Features>(
        state,
        request,
        DATABASE_MESSAGE,
    )
    .await?;
    let existing = load_existing(state.reads.as_ref(), agent_id).await?;
    Ok((prepared, existing))
}

// The identity checks, the card merge, the write and the registry swap, in LiteLLM's order.
async fn write_existing<Body, Store, Reads, Urls, Registry, Features>(
    state: &AgentWriteState<Store, Reads, Urls, Registry, Features>,
    request: Request,
    agent_id: &str,
) -> Response
where
    Body: ExistingWriteBody + DeserializeOwned,
    Store: AgentWriteStore,
    Reads: AgentReads,
    Urls: ProxyUrls,
    Registry: AgentWriteRegistry,
    Features: AgentFeatureGate,
{
    let (Prepared { facts, body }, existing) =
        match read_existing::<Body, Store, Reads, Urls, Registry, Features>(
            state, request, agent_id,
        )
        .await
        {
            Ok(read) => read,
            Err(response) => return *response,
        };
    if let Err(response) = check_existing_agent(&state.identity, &body, &existing) {
        return *response;
    }
    let updated_by = facts.user_id.as_deref().unwrap_or(UNKNOWN_UPDATER);
    let stored = match body.merge_card(state.urls.as_ref(), &facts, agent_id) {
        Ok(stored) => stored,
        Err(response) => return *response,
    };
    let result = match stored
        .store(state.store.as_ref(), agent_id, updated_by)
        .await
    {
        Ok(result) => result,
        Err(error) => return write_failure(AgentWriteError::Persistence(error), LOG_PREFIX),
    };
    if let Err(error) =
        replace_registry_entry(state.registry.as_ref(), &existing, &result, agent_id)
    {
        return write_failure(error, LOG_PREFIX);
    }
    redacted_answer(&result, state.jwt, state.masker.as_ref(), LOG_PREFIX)
}

// AgentConfig replaces (PUT) and PatchAgentRequest patches (PATCH); everything else comes from the record.
pub(crate) trait ExistingWriteBody: Sized + Send {
    fn identity_request(&self) -> Result<IdentityRequest, AgentWriteError>;

    fn legacy_identity(&self) -> Option<&BTreeMap<String, AgentJson>>;

    fn merge_card<Urls>(
        self,
        urls: &Urls,
        facts: &RequestFacts,
        agent_id: &str,
    ) -> Result<Self, Box<Response>>
    where
        Urls: ProxyUrls;

    fn store<Store>(
        &self,
        store: &Store,
        agent_id: &str,
        updated_by: &str,
    ) -> impl Future<Output = Result<AgentResponse, AgentPersistenceError>> + Send
    where
        Store: AgentWriteStore;
}

impl ExistingWriteBody for AgentConfig {
    fn identity_request(&self) -> Result<IdentityRequest, AgentWriteError> {
        identity_request_from_config(self)
    }

    fn legacy_identity(&self) -> Option<&BTreeMap<String, AgentJson>> {
        self.litellm_params.as_ref()
    }

    fn merge_card<Urls>(
        mut self,
        urls: &Urls,
        facts: &RequestFacts,
        agent_id: &str,
    ) -> Result<Self, Box<Response>>
    where
        Urls: ProxyUrls,
    {
        self.agent_card_params = merge_stored_card(
            urls,
            facts,
            agent_id,
            self.agent_card_params.as_ref(),
            &self.agent_name,
        )?;
        Ok(self)
    }

    fn store<Store>(
        &self,
        store: &Store,
        agent_id: &str,
        updated_by: &str,
    ) -> impl Future<Output = Result<AgentResponse, AgentPersistenceError>> + Send
    where
        Store: AgentWriteStore,
    {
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

    fn merge_card<Urls>(
        mut self,
        urls: &Urls,
        facts: &RequestFacts,
        agent_id: &str,
    ) -> Result<Self, Box<Response>>
    where
        Urls: ProxyUrls,
    {
        let agent_name = self.agent_name.as_deref().unwrap_or("");
        self.agent_card_params = merge_stored_card(
            urls,
            facts,
            agent_id,
            self.agent_card_params.as_ref(),
            agent_name,
        )?;
        Ok(self)
    }

    fn store<Store>(
        &self,
        store: &Store,
        agent_id: &str,
        updated_by: &str,
    ) -> impl Future<Output = Result<AgentResponse, AgentPersistenceError>> + Send
    where
        Store: AgentWriteStore,
    {
        store.patch_agent(agent_id, self, updated_by)
    }
}

// A card on the request is merged and written back; without one the stored card stays as it is.
fn merge_stored_card<Urls>(
    urls: &Urls,
    facts: &RequestFacts,
    agent_id: &str,
    upstream: Option<&AgentCard>,
    agent_name: &str,
) -> Result<Option<AgentCard>, Box<Response>>
where
    Urls: ProxyUrls,
{
    let Some(card) = upstream else {
        return Ok(None);
    };
    let proxy_base = urls.custom_url(&facts.request_base_url, &facts.root_path);
    match build_merged_agent_card(card, agent_id, &proxy_base, agent_name) {
        Ok(merged) => Ok(Some(merged)),
        Err(error) => Err(Box::new(write_failure(error, LOG_PREFIX))),
    }
}

// The stored row, or the 404 both write routes answer before they check the identity request.
async fn load_existing<Reads>(reads: &Reads, agent_id: &str) -> Result<AgentResponse, Box<Response>>
where
    Reads: AgentReads,
{
    let row = match reads.agent_row(agent_id).await {
        Ok(row) => row,
        Err(error) => {
            return Err(Box::new(write_failure(
                AgentWriteError::Read(error),
                LOG_PREFIX,
            )));
        }
    };
    let Some(existing) = row else {
        let detail = format!("Agent with ID {agent_id} not found");
        return Err(Box::new(
            AgentWriteError::NotFound { detail }.into_response(),
        ));
    };
    Ok(existing)
}

// The identity request against the stored agent, then reject_legacy_identity.
fn check_existing_agent<Body>(
    settings: &IdentitySettings,
    body: &Body,
    existing: &AgentResponse,
) -> Result<(), Box<Response>>
where
    Body: ExistingWriteBody,
{
    let identity = match body.identity_request() {
        Ok(identity) => identity,
        Err(error) => return Err(Box::new(write_failure(error, LOG_PREFIX))),
    };
    // ast-grep-ignore: no-long-names - B4781's request check keeps its published name
    if let Err(error) = validate_managed_identity_request(&identity, Some(existing), settings) {
        return Err(Box::new(error.into_response()));
    }
    if let Err(error) = reject_legacy_identity(body.legacy_identity()) {
        return Err(Box::new(IdentityAdminError::from(error).into_response()));
    }
    Ok(())
}

// deregister in memory, register in memory: the old name leaves, even when the write renamed the agent.
fn replace_registry_entry<Registry>(
    registry: &Registry,
    existing: &AgentResponse,
    result: &AgentResponse,
    agent_id: &str,
) -> Result<(), AgentWriteError>
where
    Registry: AgentWriteRegistry,
{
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
