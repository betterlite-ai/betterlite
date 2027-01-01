use std::fmt::Display;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::types::{LiteLlmParams, ModelDeployment, ModelInfo};
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::chat_response_stream::driver::ChatResponseStream;
use betterlite_core::api::chat_response_stream_items::{
    snapshot::StreamAssembly, sources::EventSources,
};
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::api::responses_chat_call::completions::{
    CompletionBody, CompletionClient, CompletionOutput,
};
use betterlite_core::api::responses_chat_call::handler::response_handler;
use betterlite_core::api::responses_chat_call::records::{
    CallOutcome, CompletionArguments, ResponseCall, ResponseChatCall,
};
use betterlite_core::api::responses_chat_call::source::ResponsesChunkSource;
use betterlite_core::api::responses_create::bridge::{
    BridgeCall, ChatBridge, Created, StampedResponse,
};
use betterlite_core::api::responses_create::error::BridgeError;
use betterlite_core::api::responses_create_http::service::{CreateLive, StreamSetup};
use betterlite_core::api::responses_stream_driver::source::{PayloadSource, SourceFailure};
use betterlite_core::shadow_requests::surfaces::environment::{NoBridge, NoParameters};
use betterlite_http::error::StreamReadError;
use betterlite_models::decisions::Json;
use betterlite_models::resolution::{ResolutionError, ResolutionRequest};
use betterlite_openai::api::responses_objects::request_params::ResponsesApiRequestParams;
use betterlite_openai::chat::deployment::{ChatDeployment, DeploymentError};
use betterlite_openai::chat::{ChatRequest, execution::ChatError};
use betterlite_prompts::arguments::json::Json as PromptJson;
use betterlite_streaming::collected_assembly::{assemble_collected, counter::CollectedCounter};
use betterlite_streaming::streamed_response_assembly::{AssemblyError, response::Response};
use futures_util::{StreamExt as _, TryStreamExt as _};
use indexmap::IndexMap;
use secrecy::SecretString;
use serde::Deserialize;
use serde::de::Error as _;

use super::session::SessionState;

mod history;

// The chat-completions bridge over the session, with the call's own base and key when it named them.
pub(crate) struct Bridge<'call> {
    pub(crate) state: Arc<SessionState>,
    pub(crate) api_base: Option<&'call str>,
    pub(crate) api_key: Option<&'call SecretString>,
}

#[async_trait]
impl ChatBridge<()> for Bridge<'_> {
    #[cfg_attr(test, mutants::skip)]
    async fn respond(
        &self,
        call: &BridgeCall<'_>,
        _context: (),
    ) -> Result<Created<()>, BridgeError> {
        let prepared = bridge_request(call)?;
        let deps = ResponseChatCall {
            completions: self,
            limits: ApiLimits::default(),
            cache: Arc::clone(&self.state.tool_calls),
            parameters: &NoParameters,
            probe: &NoBridge,
            route_all_openai_to_responses: false,
        };
        let request = ResponseCall {
            model: call.model,
            request: &prepared.request,
            custom_llm_provider: call.custom_llm_provider,
            stream: call.stream,
            extra_headers: prepared.headers.as_ref(),
            kwargs: &prepared.kwargs,
            logging: None,
            sources: EventSources::system(),
            context: Assembly,
        };
        // LiteLLM's sync handler never runs the session hook
        let outcome = if call.is_async {
            history::merged(&deps, request).await?
        } else {
            response_handler(&deps, request)
                .await
                .map_err(bridge_error)?
        };
        Ok(bridge_answer(outcome, call))
    }
}

#[cfg_attr(test, mutants::skip)]
fn bridge_error<E>(error: E) -> BridgeError
where
    E: Display,
{
    BridgeError {
        message: error.to_string(),
        class: None,
    }
}

struct BridgeRequest {
    request: ResponsesApiRequestParams,
    headers: Option<Json>,
    kwargs: IndexMap<String, Json>,
}

#[cfg_attr(test, mutants::skip)]
fn bridge_request(call: &BridgeCall<'_>) -> Result<BridgeRequest, BridgeError> {
    let mut fields = call.request.clone();
    fields.insert(
        String::from("model"),
        PromptJson::Text(call.model.to_owned()),
    );
    fields.insert(
        String::from("input"),
        transcode(call.input).map_err(bridge_error)?,
    );
    Ok(BridgeRequest {
        request: transcode(&fields).map_err(bridge_error)?,
        kwargs: transcode(call.kwargs).map_err(bridge_error)?,
        headers: call
            .extra_headers
            .map(transcode)
            .transpose()
            .map_err(bridge_error)?,
    })
}

#[cfg_attr(test, mutants::skip)]
fn bridge_answer(outcome: CallOutcome<Assembly>, call: &BridgeCall<'_>) -> Created<()> {
    match outcome {
        CallOutcome::Response(assembled) => Created::Responses(Box::new(StampedResponse {
            response: assembled.response,
            hidden: IndexMap::new(),
        })),
        CallOutcome::Stream(stream) => Created::Live(Box::new(CreateLive {
            setup: StreamSetup {
                model: call.model.to_owned(),
                custom_llm_provider: call.custom_llm_provider.unwrap_or("openai").to_owned(),
                litellm_metadata: None,
                request_data: None,
                call_type: Some(String::from("responses")),
            },
            source: Box::new(ChatChunks { stream: *stream }),
        })),
    }
}

struct ChatChunks {
    stream: ChatResponseStream<ResponsesChunkSource, Assembly>,
}

#[async_trait]
impl PayloadSource for ChatChunks {
    #[cfg_attr(test, mutants::skip)]
    async fn next_payload(&mut self) -> Option<Result<Vec<u8>, SourceFailure>> {
        match self.stream.next_event_async().await {
            Ok(Some(event)) => Some(
                serde_json::to_vec(&event)
                    .map_err(|error| SourceFailure::Decode(error.to_string())),
            ),
            Ok(None) => None,
            Err(error) => Some(Err(SourceFailure::Decode(error.to_string()))),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum BridgeCompletionError {
    #[error("the bridged chat request has no model")]
    MissingModel,
    #[error("the bridged chat model could not be resolved: {source}")]
    Resolution {
        #[from]
        source: ResolutionError,
    },
    #[error("the bridged chat deployment could not be built: {source}")]
    Deployment {
        #[from]
        source: DeploymentError,
    },
    #[error("the bridged chat request is not valid JSON: {source}")]
    Encode {
        #[source]
        source: serde_json::Error,
    },
    #[error(transparent)]
    Chat(#[from] ChatError),
}

#[derive(Deserialize)]
struct BridgeModel {
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    custom_llm_provider: Option<String>,
}

impl CompletionClient for Bridge<'_> {
    type Error = BridgeCompletionError;

    #[cfg_attr(test, mutants::skip)]
    async fn completion(
        &self,
        arguments: &CompletionArguments,
    ) -> Result<CompletionOutput, BridgeCompletionError> {
        let mut fields = arguments.fields.clone();
        fields.shift_remove("_skip_responses_api_bridge");
        let encoded = serde_json::to_vec(&fields)
            .map_err(|source| BridgeCompletionError::Encode { source })?;
        let request: ChatRequest = serde_json::from_slice(&encoded)
            .map_err(|source| BridgeCompletionError::Encode { source })?;
        let named: BridgeModel = serde_json::from_slice(&encoded)
            .map_err(|source| BridgeCompletionError::Encode { source })?;
        let deployment =
            self.deployment(named.model.as_deref(), named.custom_llm_provider.as_deref())?;
        if request.stream {
            let response = self.state.executor.stream(&deployment, &request).await?;
            let body = response.body_stream().map_err(StreamReadError::from);
            return Ok(CompletionOutput::Stream(CompletionBody(body.boxed())));
        }
        let outcome = self.state.executor.send(&deployment, &request).await?;
        let response = serde_json::to_vec(&outcome.response)
            .and_then(|bytes| serde_json::from_slice(&bytes))
            .map_err(|source| BridgeCompletionError::Encode { source })?;
        Ok(CompletionOutput::Response(Box::new(response)))
    }
}

impl Bridge<'_> {
    // get_llm_provider over the session, then the deployment the chat executor sends to.
    #[cfg_attr(test, mutants::skip)]
    fn deployment(
        &self,
        model: Option<&str>,
        provider: Option<&str>,
    ) -> Result<ChatDeployment, BridgeCompletionError> {
        let Some(named_model) = model else {
            return Err(BridgeCompletionError::MissingModel);
        };
        let resolved = self.state.resolve(&ResolutionRequest {
            model: named_model,
            custom_llm_provider: provider,
            api_base: self.api_base,
            api_key: self.api_key,
        })?;
        let deployment = ModelDeployment {
            model_name: named_model.to_owned(),
            litellm_params: LiteLlmParams {
                ssl_verify: None,
                model: Some(format!("{}/{}", resolved.provider.slug(), resolved.model)),
                api_base: resolved.api_base.filter(|base| !base.is_empty()),
                api_key: resolved.api_key.or_else(|| self.api_key.cloned()),
                api_version: None,
                timeout: None,
                stream_timeout: None,
                max_retries: None,
                rpm: None,
                tpm: None,
                weight: None,
            },
            model_info: ModelInfo {
                id: Some(named_model.to_owned()),
                access_groups: Vec::new(),
            },
        };
        Ok(ChatDeployment::resolve_with(
            &deployment,
            &self.state.defaults,
            provider,
            &self.state.context(),
        )?)
    }
}

struct Assembly;

impl StreamAssembly for Assembly {
    #[cfg_attr(test, mutants::skip)]
    fn assemble(
        &self,
        chunks: &[IndexMap<String, Json>],
    ) -> Result<Option<Response>, AssemblyError> {
        let decoded = chunks
            .iter()
            .map(transcode)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| serde_json::Error::custom(error.to_string()))?;
        let counter = CollectedCounter::bundled()
            .ok_or_else(|| serde_json::Error::custom("bundled tokenizer unavailable"))?;
        assemble_collected(&decoded, &counter, chrono::Utc::now().timestamp())
            .map_err(|error| AssemblyError::from(serde_json::Error::custom(error.to_string())))
    }
}
