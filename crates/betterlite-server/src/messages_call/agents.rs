use std::collections::BTreeMap;
use std::sync::Arc;
use tokio::sync::OnceCell;

use betterlite_a2a::version_convert::JsonObject;
use betterlite_auth::agent_access::allowed::is_agent_allowed;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::agents::AgentResponse;
use betterlite_core::agents::json::AgentJson;
use betterlite_core::api::response_id_traversal::response_id::{ResponseRewriteError, transcode};
use betterlite_http::proxy::ProxiedClient;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_proxy::agent_endpoints::a2a_routing::error::RoutingError;
use betterlite_proxy::agent_endpoints::a2a_routing::ports::{
    AgentLookup, CompletionBridge, InvocationGate,
};
use betterlite_proxy::agent_endpoints::a2a_routing::{
    A2aModelRequest, RoutingAuth, route_a2a_model,
};
use betterlite_sdk::call_wrapper::error::plain_error;
use serde::Serialize;
use serde_json::value::RawValue;

use super::MessagesCallError;
use super::outcome::MessagesOutcome;
use crate::app::agents::services::AgentServices;
use crate::app::inference::router_routing::failure::class_failure;
use crate::app::inference::sdk_hooks::messages::status_class;
use crate::registry_read_through::lookup::get_agent_with_read_through;

mod completion;

pub struct AgentRoute {
    pub(crate) client: ProxiedClient,
    pub(crate) services: Arc<AgentServices>,
    pub(crate) caller: Arc<UserAPIKeyAuth>,
}

// Only the URL and identity are needed. Never copy agent credentials into a request.
#[derive(Serialize)]
struct Destination {
    agent_id: String,
    agent_name: String,
    identity_managed: bool,
    agent_card_params: BTreeMap<String, Box<RawValue>>,
}

struct AgentBridge<'a> {
    route: &'a AgentRoute,
    params: OnceCell<BTreeMap<String, Box<RawValue>>>,
}

impl AgentLookup for AgentBridge<'_> {
    type Failure = ResponseRewriteError;

    async fn get(&self, id_or_name: &str) -> Result<Option<AgentResponse>, Self::Failure> {
        let reads = &self.route.services.access_groups;
        let found = get_agent_with_read_through(reads, &reads.read_through, id_or_name).await;
        found
            .map(|mut agent| {
                self.params
                    .get_or_init(|| async { agent.litellm_params.unwrap_or_default() })
                    .await;
                agent.agent_card_params.retain(|name, _| name == "url");
                transcode(&Destination {
                    agent_id: agent.agent_id,
                    agent_name: agent.agent_name,
                    identity_managed: agent.identity_managed,
                    agent_card_params: agent.agent_card_params,
                })
            })
            .transpose()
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
    type Output = Result<MessagesOutcome, MessagesCallError>;

    async fn call(&self, _route_type: &str, data: JsonObject) -> Self::Output {
        let reply = completion::complete(&self.route.client, self.params.get(), data).await;
        reply.map_err(|error| {
            let message = error.to_string();
            let class =
                status_class(error.status(), &message).unwrap_or_else(|| plain_error(&message));
            class_failure(&class)
        })
    }
}

impl AgentRoute {
    pub(super) async fn invoke(
        &self,
        data: JsonMap,
        is_proxy_admin: bool,
    ) -> Option<Result<MessagesOutcome, MessagesCallError>> {
        let request = A2aModelRequest {
            model: data.get("model").cloned().unwrap_or(AgentJson::Null),
            route_type: "anthropic_messages".to_owned(),
            data: JsonObject::from_iter(data),
            auth: Some(RoutingAuth {
                is_proxy_admin,
                key: Arc::clone(&self.caller),
            }),
        };
        let bridge = AgentBridge {
            route: self,
            params: OnceCell::new(),
        };
        let error = match route_a2a_model(&bridge, self, &bridge, request).await {
            Ok(answer) => return answer,
            Err(RoutingError::ModelNotFound(missing)) => MessagesCallError::NotFound(missing),
            Err(refused @ RoutingError::Forbidden { .. }) => {
                let message = refused.to_string();
                let class = status_class(403, &message).unwrap_or_else(|| plain_error(&message));
                class_failure(&class)
            }
            Err(error @ RoutingError::Lookup { .. }) => {
                class_failure(&plain_error(&error.to_string()))
            }
        };
        Some(Err(error))
    }
}
