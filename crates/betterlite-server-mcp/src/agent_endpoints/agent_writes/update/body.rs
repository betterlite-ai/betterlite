use std::collections::BTreeMap;
use std::future::Future;

use axum::response::Response;
use betterlite_core::agents::AgentConfig;
use betterlite_core::agents::AgentResponse;
use betterlite_core::agents::PatchAgentRequest;
use betterlite_core::agents::card::AgentCard;
use betterlite_core::agents::json::AgentJson;

use super::LOG_PREFIX;
use crate::agent_endpoints::agent_writes::AgentWriteStore;
use crate::agent_endpoints::agent_writes::ProxyUrls;
use crate::agent_endpoints::agent_writes::card::build_merged_agent_card;
use crate::agent_endpoints::agent_writes::error::AgentWriteError;
use crate::agent_endpoints::agent_writes::error::write_failure;
use crate::agent_endpoints::agent_writes::identity_request::identity_request_from_config;
use crate::agent_endpoints::agent_writes::identity_request::identity_request_from_patch;
use crate::agent_endpoints::agent_writes::state::RequestFacts;
use crate::agent_endpoints::identity_admin::validate::IdentityRequest;
use crate::agent_persistence::error::AgentPersistenceError;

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
