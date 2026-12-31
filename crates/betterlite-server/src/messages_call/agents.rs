use self::completion::AgentError;
use super::{Arc, JsonMap, LoggingState, MessagesCallError, MessagesDispatch, Mutex};
use crate::app::agents::services::AgentServices;
use crate::app::inference::router_routing::failure::class_failure;
use crate::app::inference::sdk_hooks::continuation::{Direct, DirectResult};
use crate::app::inference::sdk_hooks::messages::status_class;
use crate::registry_read_through::lookup::get_agent_with_read_through;
use crate::spend::estimates::counter::TokenizerCounter;
use crate::state::ServerState;
use async_trait::async_trait;
use betterlite_a2a::version_convert::JsonObject;
use betterlite_auth::agent_access::allowed::is_agent_allowed;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::agents::AgentResponse;
use betterlite_core::agents::json::AgentJson;
use betterlite_core::api::response_id_traversal::response_id::{ResponseRewriteError, transcode};
use betterlite_provider::a2a_chat::registry::RegisteredA2aAgent;
use betterlite_proxy::agent_endpoints::a2a_routing::{
    A2aModelRequest, RoutingAuth,
    error::RoutingError,
    ports::{AgentLookup, CompletionBridge, InvocationGate},
    route_a2a_model,
};
use betterlite_sdk::call_wrapper::error::plain_error;
use std::sync::OnceLock;

mod completion;
pub struct AgentRoute {
    pub(crate) server: Arc<ServerState>,
    pub(crate) counter: Option<TokenizerCounter>,
    pub(crate) services: Arc<AgentServices>,
    pub(crate) caller: Arc<UserAPIKeyAuth>,
}
struct AgentBridge<'a> {
    route: &'a AgentRoute,
    params: OnceLock<RegisteredA2aAgent>,
}
impl AgentLookup for AgentBridge<'_> {
    type Failure = ResponseRewriteError;
    async fn get(&self, id_or_name: &str) -> Result<Option<AgentResponse>, Self::Failure> {
        let reads = &self.route.services.access_groups;
        let lookup = get_agent_with_read_through(reads, &reads.read_through, id_or_name);
        let Some(mut agent) = lookup.await else {
            return Ok(None);
        };
        let settings = RegisteredA2aAgent {
            litellm_params: transcode(&agent.litellm_params.take().unwrap_or_default())?,
            agent_card_params: transcode(&agent.agent_card_params)?,
        };
        self.params.get_or_init(|| settings);
        agent.agent_card_params.retain(|name, _| name == "url");
        transcode(&agent).map(Some)
    }
}
impl InvocationGate for AgentRoute {
    type Key = Arc<UserAPIKeyAuth>;
    async fn is_allowed(&self, agent_id: &str, auth: Option<&RoutingAuth<Self::Key>>) -> bool {
        let key = auth.map(|caller| caller.key.as_ref());
        Box::pin(is_agent_allowed(&self.services.access, agent_id, key))
            .await
            .inspect_err(|error| tracing::warn!(%error, "agent access check failed"))
            .unwrap_or(false)
    }
}
impl CompletionBridge for AgentBridge<'_> {
    type Output = DirectResult;
    async fn call(&self, _route_type: &str, data: JsonObject) -> Self::Output {
        let state = &self.route.server;
        let port = Direct {
            state,
            dispatch: self,
            logging: None,
        };
        port.call(JsonMap::from_iter(data)).await
    }
}
#[async_trait]
impl MessagesDispatch for AgentBridge<'_> {
    async fn dispatch(
        &self,
        data: JsonMap,
        _logging: Option<Arc<Mutex<LoggingState>>>,
    ) -> DirectResult {
        let reply = completion::complete(self.route, self.params.get(), data).await;
        match reply {
            Ok(answer) => Ok(answer),
            Err(error @ AgentError::Refused(code)) => Err(refused(code, &error.to_string())),
            Err(error) => Err(refused(502, &error.to_string())),
        }
    }
}
fn refused(status: u16, message: &str) -> MessagesCallError {
    match status_class(status, message) {
        Some(class) => class_failure(&class),
        None => class_failure(&plain_error(message)),
    }
}
impl AgentRoute {
    pub(super) async fn invoke(&self, data: JsonMap, is_proxy_admin: bool) -> Option<DirectResult> {
        let key = Arc::clone(&self.caller);
        let auth = Some(RoutingAuth {
            is_proxy_admin,
            key,
        });
        let request = A2aModelRequest {
            model: data.get("model").cloned().unwrap_or(AgentJson::Null),
            route_type: "anthropic_messages".to_owned(),
            data: JsonObject::from_iter(data),
            auth,
        };
        let params = OnceLock::new();
        let bridge = AgentBridge {
            route: self,
            params,
        };
        let error = match route_a2a_model(&bridge, self, &bridge, request).await {
            Ok(answer) => return answer,
            Err(RoutingError::ModelNotFound(missing)) => MessagesCallError::NotFound(missing),
            Err(error @ RoutingError::Forbidden { .. }) => refused(403, &error.to_string()),
            Err(error @ RoutingError::Lookup { .. }) => refused(500, &error.to_string()),
        };
        Some(Err(error))
    }
}
