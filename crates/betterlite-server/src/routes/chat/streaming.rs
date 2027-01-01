use betterlite_bedrock::aws_endpoints::live_reads::AttemptKeys;
use betterlite_provider::bedrock_dispatch::BedrockChatResult;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use async_trait::async_trait;
use axum::http::HeaderMap;
use betterlite_config::sections::mock_response::selection::resolve_mock;
use betterlite_config::types::Config;
use betterlite_core::api::subscription_dispatch::SubscriptionRuntime;
use betterlite_core::operation::chat::{
    ChatCall, ChatCallInput, ChatCompletionAnswer, ChatFailure, ChatResult, ChatStreamAnswer,
    TextCallMode,
};
use betterlite_error::envelope::{ErrorObject, ErrorResponse, WireField};
use betterlite_http::proxy::UpstreamResponse;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::controls::control_options::ControlOptions;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::execution::{ChatError, ChatExecutor};
use betterlite_openai::chat::{ChatRequest, RequestError, client_mock};
use betterlite_openai::completion_chat_bridge::{
    ChatEndpoint, chat_endpoint, text_endpoint_model, text_request,
};
use betterlite_openai::text_completion_execution::failure::CompletionFailure;
use betterlite_openai::text_completion_execution::log::TracingCompletionLog;
use betterlite_openai::text_completion_execution::request::prepared::PreparedText;
use betterlite_openai::text_completion_execution::{
    CompletionCallAnswer, CompletionExecutor, CompletionSend,
};
use betterlite_provider::anthropic_dispatch::gateway::runtime::AnthropicRuntime;
use betterlite_provider::azure_dispatch::call::Composition;
use betterlite_provider::operation::OperationResult;
use betterlite_provider::regional_host_dispatch::gateway::runtime::RegionalRuntime;
use betterlite_provider::self_hosted_dispatch::runtime::SelfHostedRuntime;
use betterlite_server_ops::config_overlay_port::runtime_overrides::RuntimeOverrides;
use betterlite_tokenizer::count::Counter;
use betterlite_tokenizer::count::runtime::runtime_counter;

use crate::routes::completions::streaming::system_first::system_messages_first;
use crate::routes::completions::streaming::{StreamRoute, StreamUsage, provider_stream};
use crate::server::chat_setup::legacy_providers::LegacyProviders;
use crate::server::chat_setup::provider_call::{Runtimes, answer_chat, control_options};
use crate::server::error::{ChatCallsError, chat_failure};
use crate::state::ServerState;

use self::mock::mock_stream;
use self::relay::{AnthropicAnswer, answered_result, anthropic_answer, relayed_stream};

// the existing chat implementation, reached through the dispatch pipeline's port
pub(crate) struct ChatCalls {
    pub(crate) executor: Arc<ChatExecutor>,
    pub(crate) counter: Arc<Counter>,
    pub(crate) anthropic: Arc<AnthropicRuntime>,
    pub(crate) owns_bedrock: bool,
    pub(crate) bedrock_key: Option<String>,
    pub(crate) bedrock_keys: Option<AttemptKeys>,
    pub(crate) handoff: Option<Arc<Mutex<Vec<ChatRequest>>>>,
    pub(crate) regional: Arc<RegionalRuntime>,
    pub(crate) self_hosted: Arc<SelfHostedRuntime>,
    pub(crate) subscription: Arc<SubscriptionRuntime>,
    pub(crate) azure: Arc<Composition>,
    // the one text executor bridged chat calls send through, so its completion sets are built once per map
    pub(crate) completion: CompletionExecutor,
    pub(crate) legacy: Arc<LegacyProviders>,
    // litellm_settings.openai_system_messages_first at startup; a stored row in overrides replaces it per call
    pub(crate) system_first: bool,
    pub(crate) overrides: Arc<RuntimeOverrides>,
}

impl ChatCalls {
    pub(crate) fn new(
        config: &Config,
        executor: Arc<ChatExecutor>,
        state: &ServerState,
    ) -> Result<Self, ChatCallsError> {
        let counter = runtime_counter(
            config,
            &Arc::new(executor.client.clone()),
            &executor.model_cost.load().catalog,
        )?;
        let content = &config.sections.openai_chat_content;
        let completion =
            CompletionExecutor::new(executor.client.clone(), Arc::clone(&executor.model_cost));
        Ok(Self {
            owns_bedrock: Arc::ptr_eq(&state.executor, &executor),
            bedrock_key: None,
            bedrock_keys: None,
            handoff: None,
            executor,
            counter: Arc::new(counter),
            anthropic: state.anthropic_runtime.runtime.clone()?,
            regional: state.regional_runtime.runtime.clone()?,
            self_hosted: state.self_hosted_runtime.runtime.clone()?,
            subscription: Arc::clone(&state.subscription_runtime),
            azure: Arc::clone(&state.azure_runtime.composition),
            completion,
            legacy: Arc::clone(&state.shared.legacy_providers),
            system_first: content.openai_system_messages_first,
            overrides: Arc::clone(&state.shared.config_sync.runtime_overrides),
        })
    }

    fn apply_bedrock_key(&self, deployment: &mut ChatDeployment) {
        if let Some(key) = &self.bedrock_key {
            deployment.model_id.clone_from(key);
        }
    }

    // every runtime a call through this port reaches, with the request's logging state an xAI failure posts on
    fn runtimes<'call>(
        &'call self,
        logging: Option<&'call Mutex<LoggingState>>,
    ) -> Runtimes<'call> {
        Runtimes {
            anthropic: Some(&self.anthropic),
            regional: Some(&self.regional),
            self_hosted: Some(&self.self_hosted),
            subscription: Some(&self.subscription),
            azure: &self.azure,
            logging,
            legacy: Some(&self.legacy),
            system_messages_first: system_messages_first(&self.overrides, self.system_first),
        }
    }
}

#[async_trait]
impl ChatCall for ChatCalls {
    fn prepare(&self, request: &ChatRequest) -> Result<ControlOptions, ChatFailure> {
        control_options(request).map_err(ChatFailure::from)
    }

    async fn complete(
        &self,
        mut call: ChatCallInput<'_>,
        control: ControlOptions,
    ) -> Result<ChatCompletionAnswer, ChatFailure> {
        self.apply_bedrock_key(&mut call.deployment);
        let (result, upstream_headers, upstream_time) = answer_chat(
            &self.executor,
            call.request,
            &call.deployment,
            control,
            self.runtimes(call.logging),
        )
        .await
        .map_err(chat_failure)?;
        if let OperationResult::BedrockChat(BedrockChatResult::Complete(body)) = result {
            #[rustfmt::skip]
            return Ok(ChatCompletionAnswer{body,upstream_headers,upstream_time});
        }
        if matches!(result, OperationResult::Anthropic(_)) {
            let AnthropicAnswer::Reply(answer) =
                anthropic_answer(result, upstream_headers, upstream_time)?
            else {
                return Err(ChatFailure::Mismatched);
            };
            return Ok(answer);
        }
        let (completion, recovered) = recovery::completed(
            self,
            result,
            upstream_headers,
            call.request.model.as_deref(),
        )
        .await?;
        let body = serde_json::to_vec(&completion)
            .map_err(|source| ChatFailure::Route(ChatError::Encode { source }))?;
        #[rustfmt::skip]
        let answer=ChatCompletionAnswer { body, upstream_headers: recovered, upstream_time };
        Ok(answer)
    }

    async fn stream(
        &self,
        mut call: ChatCallInput<'_>,
        control: ControlOptions,
    ) -> Result<ChatStreamAnswer, ChatFailure> {
        self.apply_bedrock_key(&mut call.deployment);
        let handoff = |answer| live::capture(answer, &self.executor);
        if let Some(answered) = resolved_stream(&self.executor, &call)? {
            return Ok(handoff(answered));
        }
        let started = Instant::now();
        #[rustfmt::skip]
        let route = StreamRoute { usage: StreamUsage::Chat, runtimes: self.runtimes(call.logging), aws_keys: self.bedrock_keys.as_ref(), handoff: self.handoff.as_deref() };
        let (result, upstream_headers) = provider_stream(
            &self.executor,
            &call.deployment,
            call.request,
            control,
            route,
        )
        .await
        .map_err(chat_failure)?;
        let upstream_time = started.elapsed();
        if matches!(result, OperationResult::Anthropic(_)) {
            let AnthropicAnswer::Stream(answer) =
                anthropic_answer(result, upstream_headers, upstream_time)?
            else {
                return Err(ChatFailure::Mismatched);
            };
            return Ok(handoff(answer));
        }
        if let OperationResult::OutputLimit { sent } = &result {
            let recovered = recovery::stream(self, sent, upstream_headers, upstream_time);
            return recovered.await.map(handoff);
        }
        let body = relayed_stream(result)?;
        #[rustfmt::skip]
        let answer=ChatStreamAnswer { body, upstream_headers, upstream_time };
        Ok(handoff(answer))
    }

    // main.py sends a text-completion deployment's chat request through the text endpoint
    fn endpoint(&self, deployment: &ChatDeployment) -> ChatEndpoint {
        chat_endpoint(deployment)
    }

    // The text endpoint's answer in the shape the route asked for; no provider headers reach the client.
    async fn text(
        &self,
        call: ChatCallInput<'_>,
        mode: TextCallMode,
    ) -> Result<ChatResult, ChatFailure> {
        let streamed = matches!(mode, TextCallMode::Streamed);
        let answered = bridged_send(self, &call, streamed).await?;
        answered_result(&self.executor, mode, answered, call.request)
    }
}

// the frames a mock answers a streaming call with, when this deployment has one
fn resolved_stream(
    executor: &ChatExecutor,
    call: &ChatCallInput<'_>,
) -> Result<Option<ChatStreamAnswer>, ChatFailure> {
    let (client_response, client_tool_calls) =
        client_mock(&call.request.passthrough, executor.mock.permission)
            .map_err(|source| ChatFailure::Route(ChatError::from(RequestError::Body { source })))?;
    let resolved = resolve_mock(
        executor.mock.responses.get(&call.deployment.model_id),
        client_response.as_ref(),
        client_tool_calls.as_deref(),
        call.request.choice_count,
    );
    let Some(plan) = resolved else {
        return Ok(None);
    };
    mock_stream(executor, &call.deployment, call.request, &plan).map(Some)
}

async fn bridged_send(
    calls: &ChatCalls,
    call: &ChatCallInput<'_>,
    streamed: bool,
) -> Result<CompletionCallAnswer, ChatFailure> {
    let model = text_endpoint_model(&call.deployment).ok_or(ChatFailure::Mismatched)?;
    let transport =
        text_request(&call.deployment, call.request, &model).map_err(completion_failure)?;
    let prepared = PreparedText::from_chat(transport).map_err(completion_failure)?;
    let mut logger = TracingCompletionLog;
    calls
        .completion
        .send(CompletionSend {
            deployment: &call.deployment,
            request: prepared,
            streamed,
            redactor: &calls.executor.redactor,
            logger: &mut logger,
        })
        .await
        .map_err(completion_failure)
}

// the chat route answers with the provider's own error envelope, as LiteLLM's exception path does
fn completion_failure(failure: CompletionFailure) -> ChatFailure {
    let body = ErrorResponse {
        error: ErrorObject {
            message: failure.message,
            error_type: failure.error_type.map_or(WireField::Null, WireField::Text),
            param: failure.param.map_or(WireField::Null, WireField::Text),
            code: WireField::Null,
        },
    };
    match serde_json::to_vec(&body) {
        Ok(encoded) => ChatFailure::Route(ChatError::Provider {
            response: Box::new(UpstreamResponse {
                status: failure.status,
                headers: HeaderMap::new(),
                body: encoded,
            }),
        }),
        Err(source) => ChatFailure::Route(ChatError::Encode { source }),
    }
}

pub(crate) mod items;
mod live;
mod mock;
pub(crate) mod recovery;
pub(in crate::routes) mod relay;
pub(super) mod render;
mod tests;
