use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_a2a::agentcore_transform::call::AgentCoreHandler;
use betterlite_a2a::agentcore_transform::config::{
    BedrockAgentCoreConfig, ConfigCall as AgentCoreCall,
};
use betterlite_a2a::completion_bridge::SystemSource;
use betterlite_a2a::completion_bridge::dispatch::{A2AProviderDispatch, BridgeEvents};
use betterlite_a2a::completion_bridge::params::BridgeCall;
use betterlite_a2a::langflow_config::handle_non_streaming as langflow_send;
use betterlite_a2a::provider_selector::A2AProviderConfig;
use betterlite_a2a::pydantic_ai_handler::PydanticAIHandler;
use betterlite_a2a::pydantic_ai_provider::{ProviderCall, PydanticAIProviderConfig};
use betterlite_a2a::pydantic_ai_transformation::send::{
    Delivery, ProjectedMessage, PydanticAITransformation, ReplayedStream,
};
use betterlite_a2a::watsonx_credentials::bearer::BearerTokens;
use betterlite_a2a::watsonx_credentials::token_cache::BoundedTokenCache;
use betterlite_a2a::watsonx_run::config::{Answer, ConfigCall, Reply, WatsonxRunConfig};
use betterlite_a2a::watsonx_run::handler::RunHandler;
use betterlite_a2a::watsonx_run::transport::MAX_RESPONSE_BYTES;
use betterlite_core::agents::json::AgentJson;
use futures_util::StreamExt as _;
use serde::Serialize;
use tokio::time::sleep;

use super::agentcore::A2aAgentCore;
use super::clock::A2aClock;
use super::completion::A2aCompletion;
use super::error::A2aProviderError;
use super::transports::A2aHttp;
use owned::{OwnedCall, langflow_stream};

mod owned;

type AgentCoreRequest<'call> = (
    BedrockAgentCoreConfig<A2aAgentCore, SystemSource>,
    AgentCoreCall<'call>,
);

// LiteLLM's A2AProviderConfigManager registry: each config is built for the call over adapters made once at mount
pub struct A2aProviders {
    pub http: A2aHttp,
    pub agentcore: A2aAgentCore,
    pub completion: Arc<A2aCompletion>,
    pub clock: A2aClock,
    // LiteLLM's module-level watsonx _token_cache, which every call shares for the life of the process
    pub tokens: Arc<BoundedTokenCache>,
}

// The bridge hands a provider config litellm_params and agent_extra_headers as its only keyword arguments
fn provider_kwargs(call: &BridgeCall<'_>) -> BTreeMap<String, AgentJson> {
    let litellm_params = call.litellm_params.clone().into_iter().collect();
    let mut kwargs = BTreeMap::from([(
        "litellm_params".to_owned(),
        AgentJson::Object(litellm_params),
    )]);
    if let Some(headers) = call.agent_extra_headers {
        let forwarded = headers
            .iter()
            .map(|(name, value)| (name.clone(), AgentJson::String(value.clone())))
            .collect();
        kwargs.insert(
            "agent_extra_headers".to_owned(),
            AgentJson::Object(forwarded),
        );
    }
    kwargs
}

// LiteLLM's fake streaming yields each event and then sleeps its delay before the next one
fn paced<T, I>(steps: I) -> BridgeEvents<'static, A2aProviderError>
where
    T: Serialize + Send + 'static,
    I: IntoIterator<Item = (T, Duration)> + Send + 'static,
    I::IntoIter: Send,
{
    async_stream::stream! {
        for (event, delay) in steps {
            yield serde_json::to_value(event).map_err(A2aProviderError::Encode);
            sleep(delay).await;
        }
    }
    .boxed()
}

impl A2aProviders {
    async fn pydantic<D>(&self, call: &BridgeCall<'_>) -> Result<D::Output, A2aProviderError>
    where
        D: Delivery + Send,
        D::Output: Send,
    {
        let params = serde_json::to_value(call.params).map_err(A2aProviderError::Encode)?;
        let kwargs = provider_kwargs(call);
        let request = ProviderCall {
            request_id: call.request_id,
            params: &params,
            api_base: call.api_base,
            kwargs: &kwargs,
        };
        let mut config = PydanticAIProviderConfig {
            handler: PydanticAIHandler {
                transformation: PydanticAITransformation {
                    transport: self.http.clone(),
                    source: SystemSource,
                },
            },
        };
        Ok(Box::pin(config.handle::<D>(&request)).await?)
    }

    async fn watsonx(
        &self,
        call: &BridgeCall<'_>,
        reply: Reply,
    ) -> Result<Answer, A2aProviderError> {
        let params = serde_json::to_value(call.params)
            .and_then(serde_json::from_value)
            .map_err(A2aProviderError::Params)?;
        let kwargs = provider_kwargs(call);
        let request = ConfigCall {
            request_id: call.request_id,
            params: &params,
            kwargs: &kwargs,
        };
        let mut config = WatsonxRunConfig {
            handler: RunHandler {
                transport: self.http.clone(),
                credentials: BearerTokens {
                    transport: self.http.clone(),
                    clock: self.clock,
                    store: Arc::clone(&self.tokens),
                },
                source: SystemSource,
                max_response_bytes: MAX_RESPONSE_BYTES,
            },
        };
        Ok(Box::pin(config.handle(&request, reply)).await?)
    }

    // BedrockAgentCoreA2AConfig is built per call, and the bridge always hands it litellm_params
    fn agentcore_request<'call>(&self, call: &'call BridgeCall<'_>) -> AgentCoreRequest<'call> {
        let config = BedrockAgentCoreConfig {
            handler: AgentCoreHandler {
                runtime: self.agentcore.clone(),
                ids: SystemSource,
            },
        };
        let request = AgentCoreCall {
            request_id: call.request_id,
            params: call.params,
            api_base: call.api_base,
            litellm_params: Some(call.litellm_params),
            agent_extra_headers: call.agent_extra_headers,
        };
        (config, request)
    }
}

impl A2AProviderDispatch for A2aProviders {
    type Error = A2aProviderError;

    async fn handle_non_streaming(
        &self,
        config: A2AProviderConfig,
        call: &BridgeCall<'_>,
    ) -> Result<AgentJson, A2aProviderError> {
        match config {
            A2AProviderConfig::PydanticAI => {
                let answer = self.pydantic::<ProjectedMessage>(call).await?;
                serde_json::to_value(answer).map_err(A2aProviderError::Encode)
            }
            A2AProviderConfig::BedrockAgentCore => {
                let (mut agentcore, request) = self.agentcore_request(call);
                Ok(Box::pin(agentcore.handle_non_streaming(&request)).await?)
            }
            A2AProviderConfig::LangFlow => {
                let mut source = SystemSource;
                let answer = langflow_send(call, &*self.completion, &mut source);
                Ok(Box::pin(answer).await?)
            }
            A2AProviderConfig::WatsonxOrchestrate => {
                match self.watsonx(call, Reply::Message).await? {
                    Answer::Message(event) => {
                        serde_json::to_value(event).map_err(A2aProviderError::Encode)
                    }
                    Answer::Stream(_) => Err(A2aProviderError::Delivery),
                }
            }
        }
    }

    async fn handle_streaming(
        &self,
        config: A2AProviderConfig,
        call: &BridgeCall<'_>,
    ) -> Result<BridgeEvents<'static, A2aProviderError>, A2aProviderError> {
        match config {
            A2AProviderConfig::PydanticAI => {
                let replayed = self.pydantic::<ReplayedStream>(call).await?;
                Ok(paced(
                    replayed
                        .into_iter()
                        .map(|step| (step.event, step.delay_after)),
                ))
            }
            A2AProviderConfig::BedrockAgentCore => {
                let (mut agentcore, request) = self.agentcore_request(call);
                let events = Box::pin(agentcore.handle_streaming(&request)).await?;
                Ok(events
                    .map(|event| event.map_err(A2aProviderError::from))
                    .boxed())
            }
            A2AProviderConfig::LangFlow => Ok(langflow_stream(
                Arc::clone(&self.completion),
                OwnedCall::from(call),
            )),
            A2AProviderConfig::WatsonxOrchestrate => {
                match self.watsonx(call, Reply::Stream).await? {
                    Answer::Stream(steps) => Ok(paced(
                        steps.into_iter().map(|step| (step.event, step.delay_after)),
                    )),
                    Answer::Message(_) => Err(A2aProviderError::Delivery),
                }
            }
        }
    }
}
