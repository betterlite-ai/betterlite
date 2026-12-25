mod arguments;
mod calls;
mod pipeline;
mod tests;

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::env_integer::timeout::RequestTimeout;
use betterlite_config::tls::{TlsPolicy, TlsPolicyError};
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_vertex::studio_agents::config::GeminiAgentsConfig;

use self::pipeline::{failed, processed};
use crate::api::agents::collection_routes::processing::{AgentCall, AgentRequestProcessing};
use crate::api::llm_api_exception::LlmApiFailure;
use crate::app::inference::router_calls::RouterCalls;
use crate::app::inference::router_routing::RoutedCalls;
use crate::state::ServerState;

// ProxyBaseLLMRequestProcessing for the five managed agent routes, built once per server; calls are RouterCalls' completion and generic calls
pub struct GoogleAgents {
    state: Arc<ServerState>,
    calls: RoutedCalls,
    setup: Arc<AgentSetup>,
}

// what every agent call reads besides its request: the Gemini config, the TLS policy and litellm.request_timeout
struct AgentSetup {
    config: GeminiAgentsConfig,
    tls: TlsPolicy,
    request_timeout: RequestTimeout,
}

impl GoogleAgents {
    pub fn new(
        state: &Arc<ServerState>,
        calls: &RouterCalls,
        environment: &BTreeMap<String, String>,
    ) -> Result<Self, TlsPolicyError> {
        let sections = &state.config.sections;
        Ok(Self {
            state: Arc::clone(state),
            calls: RoutedCalls::from(calls),
            setup: Arc::new(AgentSetup {
                config: GeminiAgentsConfig {
                    settings: sections.studio_identity.clone(),
                },
                tls: TlsPolicy::resolve(&state.config, environment, None)?,
                request_timeout: sections.routing_timeouts.global,
            }),
        })
    }
}

#[async_trait]
impl AgentRequestProcessing<UserAPIKeyAuth> for GoogleAgents {
    // the processor answers its own failures, since _handle_llm_api_exception reads self.data as the call steps left it
    async fn process(
        &self,
        call: AgentCall<'_, UserAPIKeyAuth>,
    ) -> Result<Response, LlmApiFailure> {
        Ok(Box::pin(processed(self, call)).await)
    }

    async fn handle_exception(
        &self,
        failure: LlmApiFailure,
        data: &JsonMap,
        key: &UserAPIKeyAuth,
    ) -> Response {
        Box::pin(failed(self, failure, data.clone(), key)).await
    }
}
