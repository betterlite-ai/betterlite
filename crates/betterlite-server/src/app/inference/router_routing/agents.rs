use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_a2a::version_convert::JsonObject;
use betterlite_auth::agent_access::allowed::is_agent_allowed;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::vector_index_admin::auth_is_proxy_admin;
use betterlite_config::sections::settings::JsonValue;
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

use super::failure::class_failure;
use super::{A2A_PREFIX, RouterRouting, RouterTarget, completion::CompletionCall};
use crate::app::agents::services::AgentServices;
use crate::app::inference::router_calls::text_executors::COMPLETION;
use crate::messages_call::MessagesCallError;
use crate::messages_call::outcome::{MessagesDispatch, MessagesOutcome, MessagesRouting};
use crate::registry_read_through::lookup::get_agent_with_read_through;
use crate::router_views::RouterViews;
use crate::state::shared::Shared;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_generic::RouterGeneric;

const CARD_URL: &str = "url";
const FORBIDDEN: u16 = 403;

pub struct AgentRoute {
    pub services: AgentServices,
    pub key: Option<UserAPIKeyAuth>,
    pub bridge: Arc<dyn MessagesDispatch>,
}

impl AgentRoute {
    pub(crate) fn routing(
        self,
        shared: &Shared,
        route_type: &'static str,
        generic: Arc<RouterGeneric>,
        completion: Option<CompletionCall>,
    ) -> Option<Arc<dyn MessagesRouting>> {
        shared.router_views.current()?;
        Some(Arc::new(RouterRouting {
            route_type,
            views: RouterViews {
                handle: Arc::clone(&shared.router),
            },
            target: RouterTarget::Generic(generic),
            completion,
            agents: Some(self),
            single: None,
        }))
    }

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
        match Box::pin(route_a2a_model(self, self, self, request)).await {
            Ok(routed) => routed,
            Err(error) => Some(Err(routing_failure(error, route_type))),
        }
    }
}

// A2A's ProxyModelNotFoundError keeps its 400, the access refusal is the HTTPException(403) LiteLLM raises, and a failed lookup has no status
fn routing_failure(error: RoutingError<serde_json::Error>, route: &str) -> MessagesCallError {
    let status = match error {
        RoutingError::ModelNotFound(missing) => return MessagesCallError::NotFound(missing),
        RoutingError::Forbidden { .. } => Some(FORBIDDEN),
        RoutingError::Lookup { .. } => None,
    };
    let mut failure = class_failure(&plain_error(&error.to_string()));
    if let MessagesCallError::Call(call) = &mut failure {
        call.status = status;
        if route == COMPLETION && status == Some(FORBIDDEN) {
            call.error_type = Some("None".to_owned());
            call.param = Some("None".to_owned());
        }
    }
    failure
}

#[derive(Serialize)]
struct RoutedAgent<'agent> {
    agent_id: &'agent str,
    agent_name: &'agent str,
    identity_managed: bool,
    agent_card_params: BTreeMap<&'agent str, &'agent RawValue>,
}

impl AgentLookup for AgentRoute {
    type Failure = serde_json::Error;

    async fn get(&self, id_or_name: &str) -> Result<Option<AgentResponse>, serde_json::Error> {
        let groups = &self.services.access_groups;
        let found = get_agent_with_read_through(groups, groups.read_through.as_ref(), id_or_name);
        let Some(agent) = found.await else {
            return Ok(None);
        };
        let card = agent.agent_card_params;
        let url = card.get(CARD_URL).filter(|raw| raw.get() != "null");
        let entry = url.map(|raw| (CARD_URL, raw.as_ref()));
        let fields = RoutedAgent {
            agent_id: &agent.agent_id,
            agent_name: &agent.agent_name,
            identity_managed: agent.identity_managed,
            agent_card_params: entry.into_iter().collect(),
        };
        serde_json::from_slice(&serde_json::to_vec(&fields)?).map(Some)
    }
}

impl InvocationGate for AgentRoute {
    type Key = UserAPIKeyAuth;

    async fn is_allowed(&self, agent_id: &str, auth: Option<&RoutingAuth<UserAPIKeyAuth>>) -> bool {
        let key = auth.map(|caller| &caller.key);
        let access = self.services.access.as_ref();
        Box::pin(is_agent_allowed(access, agent_id, key))
            .await
            .inspect_err(|error| tracing::warn!(%error, agent_id, "the agent access check failed"))
            .unwrap_or(false)
    }
}

impl RouterRouting {
    pub(super) async fn agent_call(
        &self,
        data: JsonMap,
    ) -> Option<Result<MessagesOutcome, MessagesCallError>> {
        let model = data.get("model").and_then(JsonValue::as_str)?;
        if !model.starts_with(A2A_PREFIX) {
            return None;
        }
        // An empty router yields a retryable model miss before any registry lookup.
        if self.single.is_some() {
            self.views.handle.get()?;
        }
        let Some(agents) = &self.agents else {
            return Some(Err(class_failure(&plain_error(&format!(
                "A2A agent routing has no agent registry on this route, so the model {model} has no agent to answer it"
            )))));
        };
        Box::pin(agents.route(self.route_type, data)).await
    }
}

impl CompletionBridge for AgentRoute {
    type Output = Result<MessagesOutcome, MessagesCallError>;

    async fn call(&self, _route_type: &str, data: JsonObject) -> Self::Output {
        self.bridge.dispatch(data.into_iter().collect(), None).await
    }
}
