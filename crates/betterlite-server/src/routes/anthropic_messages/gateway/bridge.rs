use async_trait::async_trait;
use betterlite_anthropic::stream_state::state::UuidV4;
use betterlite_core::api::messages_chat_call::ANTHROPIC_ADAPTER;
use betterlite_core::api::messages_chat_call::error::MessagesChatCallError;
use betterlite_core::api::messages_chat_call::handler::messages_handler;
use betterlite_core::api::messages_chat_call::records::{
    ChatCallOutcome, MessagesChatArguments, MessagesChatCall, MessagesChatDeps,
    MessagesChatPolicies, ReasoningPolicies,
};
use betterlite_core::api::messages_chat_call::seams::OutputTranslation;
use betterlite_core::api::messages_chat_prepare::prepare::PrepareError;
use betterlite_core::api::messages_chat_stream::view::AnthropicSseStream;
use betterlite_core::api::messages_chat_transform::settings::AdapterSettings;
use betterlite_core::api::messages_chat_transform::stream::StreamOutput;
use betterlite_core::api::messages_native_call::metadata::AnthropicMetadata;
use betterlite_core::api::messages_native_call::records::MessagesForwardCall;
use betterlite_core::api::messages_native_execute::entry::{
    MessagesEntryResult, MessagesExecuteStream,
};
use betterlite_core::api::messages_native_execute::error::MessagesExecuteError;
use betterlite_core::api::messages_reasoning_route::AutoSummary;
use betterlite_core::api::summary_execution::completion::{ExecutorCompletion, SummaryCompletion};
use betterlite_core::operation::chat::ChatFailure;
use betterlite_error::proxy_model_not_found::{ProxyModelNotFoundError, route_endpoint};
use betterlite_models::decisions::Json;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_openai::chat::execution::ChatError;
use betterlite_provider::api::messages_native_prepare::anthropic_send::failure::FailureContext;

use super::chat::{GatewayChatError, GatewayChunkSource};
use super::host::{self, GatewayHost};
use super::policies::{GatewayBridge, GatewayMetadata, GatewayParameters};
use super::{GatewayParts, render};
use crate::messages_call::MessagesCallError;

// The chat bridge: the Anthropic request translated to a chat completion and its answer translated back.
pub(super) async fn chat_entry(
    parts: &GatewayParts,
    host: &GatewayHost,
    call: MessagesForwardCall,
) -> Result<MessagesEntryResult, MessagesCallError> {
    let chat = parts
        .chat
        .as_ref()
        .map_err(|message| render::plain(message.clone()))?;
    let polyfill = parts
        .polyfill
        .as_ref()
        .map_err(|message| render::plain(message.clone()))?;
    let redactor = parts
        .redactor
        .as_ref()
        .map_err(|message| render::plain(message.clone()))?;
    let context = FailureContext {
        model: &call.model,
        provider: Some(&call.custom_llm_provider),
        redactor: redactor.as_ref(),
    };
    let metadata = call.metadata.as_ref().map(AnthropicMetadata::to_json);
    let arguments = MessagesChatArguments {
        max_tokens: call.max_tokens,
        messages: &call.messages,
        model: &call.model,
        metadata: metadata.as_ref(),
        stop_sequences: call.stop_sequences.as_deref(),
        stream: Some(call.stream),
        system: call.system.as_ref(),
        temperature: call.temperature,
        thinking: call.thinking.as_ref(),
        tool_choice: call.tool_choice.as_ref(),
        tools: call.tools.as_deref(),
        top_k: call.top_k,
        top_p: call.top_p,
        output_format: None,
    };
    let context_management = call.kwargs.get("context_management").cloned();
    let mut extras = call.kwargs.clone();
    extras.insert(
        "custom_llm_provider".to_owned(),
        Json::Text(call.custom_llm_provider.clone()),
    );
    let mut message_call = MessagesChatCall {
        arguments,
        extras,
        context_management: context_management.as_ref(),
        is_async: true,
        router: None,
        principal: None,
        logging: None,
        output: OutputTranslation::Adapter,
    };
    let parameters = GatewayParameters;
    let mut settings = AdapterSettings::new(&parameters);
    settings.auto_summary = parts.settings.behavior.reasoning_auto_summary;
    let summary = AutoSummary {
        global: parts.settings.behavior.reasoning_auto_summary,
        environment: parts
            .cache
            .environment
            .get("LITELLM_REASONING_AUTO_SUMMARY")
            .map(String::as_str),
    };
    let model_metadata = GatewayMetadata {
        cost: &host.anthropic.map,
    };
    let bridge = GatewayBridge::new(&model_metadata);
    let reasoning = ReasoningPolicies {
        provider: &host.anthropic,
        metadata: &model_metadata,
        bridge: &bridge,
    };
    let policies = MessagesChatPolicies {
        settings,
        summary,
        reasoning,
    };
    let executor = parts.executor.as_ref();
    let summary_deployment = parts.summary_model.as_deref().and_then(|group| {
        executor
            .deployments
            .iter()
            .find(|deployment| deployment.model_group == group || deployment.litellm_model == group)
    });
    let executor_completion = summary_deployment.map(|deployment| ExecutorCompletion {
        executor,
        deployment,
    });
    let proxy_router = executor_completion
        .as_ref()
        .map(|router| router as &dyn SummaryCompletion);
    let deps = MessagesChatDeps {
        policies,
        dispatcher: polyfill,
        proxy_router,
        completion: chat,
    };
    let mut keys = ModelCostKeys::default();
    let resolution = host::resolution(&host.anthropic);
    let mut environment = host::capabilities(&host.anthropic, &mut keys, &resolution);
    let outcome = messages_handler(
        &mut message_call,
        &deps,
        &ANTHROPIC_ADAPTER,
        &mut environment,
        UuidV4,
    )
    .await
    .map_err(|error| chat_failure(&context, error))?;
    match outcome {
        ChatCallOutcome::Response(message) => {
            let value = serde_json::to_value(&message)
                .and_then(serde_json::from_value)
                .map_err(|error| {
                    render::plain(format!(
                        "the anthropic messages answer is not JSON: {error}"
                    ))
                })?;
            Ok(MessagesEntryResult::Response(value))
        }
        ChatCallOutcome::Stream(output) => match output {
            StreamOutput::Async(inner) => {
                Ok(MessagesEntryResult::Stream(Box::new(ChatSseStream {
                    inner,
                })))
            }
            StreamOutput::Sync(_) => Err(render::plain(
                "the chat bridge stream is only read asynchronously".to_owned(),
            )),
        },
    }
}

// The bridge's translated events, encoded one frame per chunk before the route relays them.
struct ChatSseStream {
    inner: Box<AnthropicSseStream<GatewayChunkSource, UuidV4>>,
}

#[async_trait]
impl MessagesExecuteStream for ChatSseStream {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, MessagesExecuteError> {
        Ok(self.inner.next_frame().await)
    }
}

fn chat_failure(
    context: &FailureContext<'_>,
    error: MessagesChatCallError<GatewayChatError>,
) -> MessagesCallError {
    match error {
        MessagesChatCallError::Completion(GatewayChatError::NotFound { model }) => {
            MessagesCallError::NotFound(ProxyModelNotFoundError::new(
                route_endpoint("anthropic_messages").unwrap_or("anthropic_messages"),
                &model,
                true,
            ))
        }
        MessagesChatCallError::Completion(GatewayChatError::Failure(ChatFailure::Route(
            ChatError::Provider { response },
        ))) => {
            let text = String::from_utf8_lossy(&response.body);
            render::failure(context.status(response.status, text.as_ref()))
        }
        // the chat call's other refusals keep the chat route's own status, such as a missing key's 401
        MessagesChatCallError::Completion(GatewayChatError::Failure(ChatFailure::Route(route))) => {
            let facts = route.failure(context.redactor);
            render::called(
                facts.status,
                facts.error_type,
                facts.param,
                route.to_string(),
            )
        }
        MessagesChatCallError::Completion(GatewayChatError::Failure(
            ChatFailure::InvalidControl { source },
        )) => render::called(
            400_u16,
            "invalid_request_error".to_owned(),
            Some(source.param().to_owned()),
            source.to_string(),
        ),
        MessagesChatCallError::Preparation(PrepareError::Context(inner)) => render::context(&inner),
        other => render::plain(other.to_string()),
    }
}
