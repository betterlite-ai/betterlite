use std::convert::Infallible;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_context::non_default_params::Params as BetterliteParams;
use betterlite_core::api::response_id_traversal::response_id::{ResponseRewriteError, transcode};
use betterlite_core::api::responses_agentic_execution::executor::{
    AnthropicContinuation, ContinuationExecutor, ResponsesContinuation,
};
use betterlite_core::api::responses_compact_http::service::{ClientSource, SharedSession};
use betterlite_core::api::responses_create::bridge::Created;
use betterlite_core::api::responses_create::call::ResponsesCreateCall;
use betterlite_core::api::responses_create_http::config::Params;
use betterlite_core::api::responses_create_http::service::CreateLive;
use betterlite_core::api::responses_hook_policy::callbacks::{
    DeploymentHookDispatcher, NamedCallbackResolver, PolicyCallback,
};
use betterlite_core::api::responses_json::json_value;
use betterlite_core::api::responses_mcp_dispatch::GatewayCreate;
use betterlite_core::api::responses_mcp_dispatch::records::DispatchCall;
use betterlite_core::api::responses_mcp_stream_round::error::StreamError;
use betterlite_core::api::responses_mcp_stream_round::provider::{
    InitialAnswer, InitialProvider, PayloadEvents, ProviderStream,
};
use betterlite_core::api::responses_provider_selection::ParameterMap;
use betterlite_core::api::responses_provider_selection::resolution::ModelResolver;
use betterlite_core::api::vector_store_http_write::error::ClientError;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_models::resolution::{ResolutionError, ResolutionRequest, ResolvedModel, resolve};
use betterlite_openai::response_input::{ResponsesInput, ResponsesTool};
use indexmap::IndexMap;
use serde::Deserialize;
use serde_json::value::RawValue;

use super::error::Failure;
use super::session::SessionState;

// B955's GatewayCreate over the Python session: every gateway round builds its own deps from this handle.
pub(crate) struct SessionGateway {
    pub(crate) state: Arc<SessionState>,
}

impl SessionGateway {
    pub(crate) fn new(state: &Arc<SessionState>) -> Self {
        Self {
            state: Arc::clone(state),
        }
    }
}

impl ClientSource for SessionGateway {
    type Client = ProxiedClient;

    #[cfg_attr(test, mutants::skip)]
    fn client(
        &self,
        _ssl_verify: Option<bool>,
        _shared_session: Option<SharedSession>,
    ) -> Result<ProxiedClient, ClientError> {
        Ok(self.state.client.clone())
    }
}

impl ModelResolver for SessionGateway {
    #[cfg_attr(test, mutants::skip)]
    fn resolve_model(
        &self,
        request: &ResolutionRequest<'_>,
    ) -> Result<ResolvedModel, ResolutionError> {
        resolve(request, &self.state.context())
    }
}

impl NamedCallbackResolver for SessionGateway {
    #[cfg_attr(test, mutants::skip)]
    fn resolve(&self, _name: &str) -> Option<PolicyCallback> {
        None
    }
}

#[async_trait]
impl DeploymentHookDispatcher for SessionGateway {
    type Error = Infallible;

    #[cfg_attr(test, mutants::skip)]
    async fn pre_call_deployment_hook(
        &self,
        _request: IndexMap<String, Json>,
        _kind: &str,
    ) -> Result<Option<IndexMap<String, Json>>, Infallible> {
        Ok(None)
    }
}

#[async_trait]
impl GatewayCreate for SessionGateway {
    type Error = Failure;

    #[cfg_attr(test, mutants::skip)]
    async fn create(&self, call: &DispatchCall) -> Result<Created<()>, Failure> {
        let request = call.create_call().map_err(|error| Failure::Gateway {
            message: format!("{error:?}"),
        })?;
        super::dispatch::run(&self.state, &request).await
    }
}

// B10256's GatewayInitialProvider, owned here because the interception keeps its provider as a 'static Arc.
#[async_trait]
impl InitialProvider for SessionGateway {
    #[cfg_attr(test, mutants::skip)]
    async fn create_initial(&self, params: &ParameterMap) -> Result<InitialAnswer, StreamError> {
        let call = stream_call(params).map_err(|error| stream_failure(error.to_string()))?;
        let created = self
            .create(&call)
            .await
            .map_err(|error| stream_failure(error.to_string()))?;
        match created {
            Created::Live(live) => Ok(InitialAnswer::Stream(provider_stream(live))),
            Created::Responses(stamped) => Ok(InitialAnswer::Complete(Box::new(stamped.response))),
            Created::Raw(_) | Created::Synthetic(_) | Created::Chat(_) => {
                Err(stream_failure(String::from(
                    "the gateway create call answered something a stream round cannot read",
                )))
            }
        }
    }
}

#[derive(Deserialize)]
struct StreamCall {
    input: ResponsesInput,
    model: String,
    #[serde(default)]
    tools: Option<Vec<ResponsesTool>>,
    #[serde(default)]
    previous_response_id: Option<String>,
    #[serde(flatten)]
    params: ParameterMap,
}

#[cfg_attr(test, mutants::skip)]
fn stream_call(params: &ParameterMap) -> Result<DispatchCall, ResponseRewriteError> {
    let mut call: StreamCall = transcode(params)?;
    call.params
        .insert(String::from("stream"), JsonValue::Bool(true));
    Ok(DispatchCall {
        input: call.input,
        model: call.model,
        tools: call.tools,
        previous_response_id: call.previous_response_id,
        params: call.params,
    })
}

#[cfg_attr(test, mutants::skip)]
fn provider_stream(live: Box<CreateLive>) -> ProviderStream {
    let CreateLive { setup, source } = *live;
    ProviderStream {
        stream: Box::new(PayloadEvents { source }),
        model: Some(setup.model),
        litellm_metadata: setup.litellm_metadata.map(metadata_params),
        custom_llm_provider: Some(setup.custom_llm_provider),
        label: String::from("ResponsesAPIStreamingIterator"),
    }
}

#[cfg_attr(test, mutants::skip)]
fn metadata_params(params: Params) -> BetterliteParams {
    params
        .into_iter()
        .map(|(name, value)| (name, json_value(&value)))
        .collect()
}

#[cfg_attr(test, mutants::skip)]
fn stream_failure(message: String) -> StreamError {
    StreamError {
        status_code: None,
        message,
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ContinuationError {
    #[error(transparent)]
    Rewrite(#[from] ResponseRewriteError),
    #[error(transparent)]
    Create(#[from] Failure),
    #[error("a Responses continuation requires a buffered Responses answer")]
    Answer,
    #[error("an Anthropic continuation requires the messages executor")]
    Anthropic,
}

// B1078's create behind the agentic loop's continuation port, over the same session.
#[async_trait]
impl ContinuationExecutor for SessionGateway {
    type Error = ContinuationError;

    #[cfg_attr(test, mutants::skip)]
    async fn responses(&self, call: &ResponsesContinuation) -> Result<Box<RawValue>, Self::Error> {
        let mut fields = call.params.clone();
        fields.extend(call.kwargs.clone());
        fields.insert(String::from("input"), transcode(&call.input)?);
        fields.insert(String::from("model"), Json::Text(call.model.clone()));
        let request: ResponsesCreateCall = transcode(&fields)?;
        match super::dispatch::run(&self.state, &request).await? {
            Created::Responses(stamped) => Ok(transcode(&stamped.response)?),
            Created::Raw(raw) => Ok(raw),
            Created::Live(_) | Created::Synthetic(_) | Created::Chat(_) => {
                Err(ContinuationError::Answer)
            }
        }
    }

    #[cfg_attr(test, mutants::skip)]
    async fn anthropic_messages(
        &self,
        _call: &AnthropicContinuation,
    ) -> Result<Box<RawValue>, Self::Error> {
        Err(ContinuationError::Anthropic)
    }
}
