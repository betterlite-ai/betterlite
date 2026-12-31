use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_a2a::version_convert::JsonObject;
use betterlite_auth::agent_access::allowed::is_agent_allowed;
use betterlite_auth::agent_policy::AgentResponse as RegisteredAgent;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::vector_index_admin::auth_is_proxy_admin;
use betterlite_core::agents::AgentResponse;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_proxy::agent_endpoints::a2a_routing::error::RoutingError;
use betterlite_proxy::agent_endpoints::a2a_routing::ports::{
    AgentLookup, CompletionBridge, InvocationGate,
};
use betterlite_proxy::agent_endpoints::a2a_routing::{
    A2aModelRequest, RoutingAuth, route_a2a_model,
};
use serde::Serialize;
use serde_json::value::RawValue;

use crate::app::agents::services::{AgentServices, ServerAccess};
use crate::messages_call::outcome::{MessagesDispatch, MessagesOutcome};
use crate::messages_call::{CallFailure, MessagesCallError};
use crate::registry_read_through::lookup::get_agent_with_read_through;

const CARD_URL: &str = "url";
const FORBIDDEN: u16 = 403;

// route_a2a_agent_request over the process's one agent registry and access resolver, the caller's key, and the route's own litellm.<route_type>
pub struct AgentRoute {
    pub services: AgentServices,
    pub key: Option<UserAPIKeyAuth>,
    pub bridge: Arc<dyn MessagesDispatch>,
}

impl AgentRoute {
    pub(super) async fn route(
        &self,
        route_type: &str,
        data: JsonMap,
    ) -> Option<Result<MessagesOutcome, MessagesCallError>> {
        let model = data.get("model").cloned()?;
        let auth = self.key.as_ref().map(|key| RoutingAuth {
            is_proxy_admin: auth_is_proxy_admin(key),
            key: key.clone(),
        });
        let request = A2aModelRequest {
            model,
            route_type: route_type.to_owned(),
            data: data.into_iter().collect(),
            auth,
        };
        let lookup = Registry(&self.services);
        let gate = Gate(self.services.access.as_ref());
        let bridge = Bridge(&self.bridge);
        match Box::pin(route_a2a_model(&lookup, &gate, &bridge, request)).await {
            Ok(routed) => routed,
            Err(error) => Some(Err(routing_failure(error))),
        }
    }
}

// A2A's ProxyModelNotFoundError keeps its 400, the access refusal is the HTTPException(403) LiteLLM raises, and a failed lookup has no status
fn routing_failure(error: RoutingError<serde_json::Error>) -> MessagesCallError {
    let status = match error {
        RoutingError::ModelNotFound(missing) => return MessagesCallError::NotFound(missing),
        RoutingError::Forbidden { .. } => Some(FORBIDDEN),
        RoutingError::Lookup { .. } => None,
    };
    MessagesCallError::Call(Box::new(CallFailure {
        status,
        message: error.to_string(),
        error_type: None,
        param: None,
        headers: BTreeMap::new(),
        timeout: None,
        cooldown: None,
        provider_headers: None,
    }))
}

// get_agent_with_read_through, read back as the fields route_a2a_model reads
struct Registry<'services>(&'services AgentServices);

#[derive(Serialize)]
struct RoutedAgent<'agent> {
    agent_id: &'agent str,
    agent_name: &'agent str,
    identity_managed: bool,
    agent_card_params: RoutedCard<'agent>,
}

// the url is the one card field route_a2a_agent_request reads, and the card type refuses keys it does not know
#[derive(Serialize)]
struct RoutedCard<'agent> {
    #[serde(skip_serializing_if = "Option::is_none")]
    url: Option<&'agent RawValue>,
}

impl AgentLookup for Registry<'_> {
    type Failure = serde_json::Error;

    async fn get(&self, id_or_name: &str) -> Result<Option<AgentResponse>, serde_json::Error> {
        let groups = &self.0.access_groups;
        let found = get_agent_with_read_through(groups, groups.read_through.as_ref(), id_or_name);
        let Some(agent) = found.await else {
            return Ok(None);
        };
        routed_agent(&agent).map(Some)
    }
}

fn routed_agent(agent: &RegisteredAgent) -> Result<AgentResponse, serde_json::Error> {
    let fields = RoutedAgent {
        agent_id: &agent.agent_id,
        agent_name: &agent.agent_name,
        identity_managed: agent.identity_managed,
        agent_card_params: RoutedCard {
            // a null url counts as absent, so the agent answers not found
            url: agent
                .agent_card_params
                .get(CARD_URL)
                .map(AsRef::as_ref)
                .filter(|raw: &&RawValue| raw.get() != "null"),
        },
    };
    serde_json::from_slice(&serde_json::to_vec(&fields)?)
}

// AgentRequestHandler.is_agent_allowed; a check that fails refuses the call
struct Gate<'access>(&'access ServerAccess);

impl InvocationGate for Gate<'_> {
    type Key = UserAPIKeyAuth;

    async fn is_allowed(&self, agent_id: &str, auth: Option<&RoutingAuth<UserAPIKeyAuth>>) -> bool {
        let key = auth.map(|caller| &caller.key);
        Box::pin(is_agent_allowed(self.0, agent_id, key))
            .await
            .inspect_err(|error| tracing::warn!(%error, agent_id, "the agent access check failed"))
            .unwrap_or(false)
    }
}

// litellm.<route_type>(**data) with the agent's api_base, which is the route's own direct dispatch
struct Bridge<'dispatch>(&'dispatch Arc<dyn MessagesDispatch>);

impl CompletionBridge for Bridge<'_> {
    type Output = Result<MessagesOutcome, MessagesCallError>;

    async fn call(&self, _route_type: &str, data: JsonObject) -> Self::Output {
        self.0.dispatch(data.into_iter().collect(), None).await
    }
}
