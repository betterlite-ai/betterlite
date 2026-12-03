use std::str::from_utf8;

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
use betterlite_core::api::messages_chat_output::output::MessageResponse;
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
use betterlite_openai::chat::RequestError;
use betterlite_openai::chat::execution::ChatError;
use betterlite_provider::api::messages_native_prepare::anthropic_send::failure::FailureContext;
use secrecy::ExposeSecret as _;

use super::chat::{GatewayChatCompletion, GatewayChatError};
use super::chunk_source::GatewayChunkSource;
use super::context::GatewayPolyfill;
use super::host::{self, GatewayHost};
use super::policies::{
    GatewayBridge, GatewayBridgeCapabilities, GatewayMetadata, GatewayParameters,
};
use super::{GatewayParts, render};
use crate::messages_call::MessagesCallError;
pub(super) async fn chat_entry(
    parts: &GatewayParts,
    host: &GatewayHost,
    call: MessagesForwardCall,
) -> Result<MessagesEntryResult, MessagesCallError> {
    let (chat, polyfill) = ports(parts)?;
    let context = failure_context(parts, &call)?;
    let metadata = call.metadata.as_ref().map(AnthropicMetadata::to_json);
    let mut message_call = message_call(&call, metadata.as_ref());
    let parameters = GatewayParameters { host };
    let model_metadata = GatewayMetadata {
        cost: &host.anthropic.map,
    };
    let bridge = GatewayBridge {
        capabilities: GatewayBridgeCapabilities {
            metadata: &model_metadata,
        },
    };
    let policies = policies(parts, host, &parameters, &model_metadata, &bridge);
    let executor_completion = summary_completion(parts);
    let proxy_router = executor_completion
        .as_ref()
        .map(|completion| -> &dyn SummaryCompletion { completion });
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
    outcome_entry(outcome)
}

fn ports(
    parts: &GatewayParts,
) -> Result<(&GatewayChatCompletion, &GatewayPolyfill), MessagesCallError> {
    let chat = parts
        .chat
        .as_ref()
        .map_err(|error| render::plain(error.to_string()))?;
    let polyfill = parts
        .polyfill
        .as_ref()
        .map_err(|error| render::plain(error.to_string()))?;
    Ok((chat, polyfill))
}

fn failure_context<'call>(
    parts: &'call GatewayParts,
    call: &'call MessagesForwardCall,
) -> Result<FailureContext<'call>, MessagesCallError> {
    let redactor = parts
        .redactor
        .as_ref()
        .map_err(|error| render::plain(error.to_string()))?;
    Ok(FailureContext {
        model: &call.model,
        provider: Some(&call.custom_llm_provider),
        redactor,
    })
}

fn message_call<'call>(
    call: &'call MessagesForwardCall,
    metadata: Option<&'call Json>,
) -> MessagesChatCall<'call> {
    let arguments = MessagesChatArguments {
        max_tokens: call.max_tokens,
        messages: &call.messages,
        model: &call.model,
        metadata,
        stop_sequences: call.stop_sequences.as_deref(),
        stream: Some(call.stream),
        system: call.system.as_ref(),
        temperature: call.temperature,
        thinking: call.thinking.as_ref(),
        tool_choice: call.tool_choice.as_ref(),
        tools: call.tools.as_deref(),
        top_k: call.top_k,
        top_p: call.top_p,
        output_format: call.kwargs.get("output_format"),
    };
    let mut extras = call.kwargs.clone();
    // LiteLLM pops both before _prepare_completion_kwargs, so neither is re-merged into the chat kwargs
    extras.shift_remove("output_format");
    extras.shift_remove("context_management");
    extras.insert(
        "custom_llm_provider".to_owned(),
        Json::Text(call.custom_llm_provider.clone()),
    );
    if let Some(api_base) = &call.api_base {
        extras.insert("api_base".to_owned(), Json::Text(api_base.clone()));
    }
    if let Some(api_key) = &call.api_key {
        extras.insert(
            "api_key".to_owned(),
            Json::Text(api_key.expose_secret().to_owned()),
        );
    }
    MessagesChatCall {
        arguments,
        extras,
        context_management: call.kwargs.get("context_management"),
        is_async: true,
        router: None,
        principal: None,
        logging: None,
        output: OutputTranslation::Adapter,
    }
}

fn policies<'seams>(
    parts: &'seams GatewayParts,
    host: &'seams GatewayHost,
    parameters: &'seams GatewayParameters<'seams>,
    metadata: &'seams GatewayMetadata<'seams>,
    bridge: &'seams GatewayBridge<'seams>,
) -> MessagesChatPolicies<'seams> {
    let mut settings = AdapterSettings::new(parameters);
    settings.auto_summary = parts.settings.behavior.reasoning_auto_summary;
    let summary = AutoSummary {
        global: parts.settings.behavior.reasoning_auto_summary,
        environment: parts
            .cache
            .environment
            .get("LITELLM_REASONING_AUTO_SUMMARY")
            .map(String::as_str),
    };
    MessagesChatPolicies {
        settings,
        summary,
        reasoning: ReasoningPolicies {
            provider: &host.anthropic,
            metadata,
            bridge,
        },
    }
}

fn summary_completion(parts: &GatewayParts) -> Option<ExecutorCompletion<'_>> {
    let group = parts.summary_model.as_deref()?;
    let deployment =
        parts.executor.deployments.iter().find(|deployment| {
            deployment.model_group == group || deployment.litellm_model == group
        })?;
    Some(ExecutorCompletion {
        executor: parts.executor.as_ref(),
        deployment,
    })
}

fn message_entry(message: &MessageResponse) -> Result<MessagesEntryResult, MessagesCallError> {
    let value = serde_json::to_value(message)
        .and_then(serde_json::from_value)
        .map_err(|error| {
            render::plain(format!(
                "the anthropic messages answer is not JSON: {error}"
            ))
        })?;
    Ok(MessagesEntryResult::Response(value))
}

fn outcome_entry(
    outcome: ChatCallOutcome<GatewayChunkSource, UuidV4>,
) -> Result<MessagesEntryResult, MessagesCallError> {
    match outcome {
        ChatCallOutcome::Response(message) => message_entry(&message),
        ChatCallOutcome::Stream(StreamOutput::Async(inner)) => {
            Ok(MessagesEntryResult::Stream(Box::new(ChatSseStream {
                inner,
            })))
        }
        ChatCallOutcome::Stream(StreamOutput::Sync(_)) => Err(render::plain(
            "the chat bridge stream is only read asynchronously".to_owned(),
        )),
    }
}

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
        MessagesChatCallError::Completion(GatewayChatError::Failure(ChatFailure::Route(route))) => {
            route_failure(context, &route)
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
        MessagesChatCallError::Completion(GatewayChatError::Request(source)) => {
            request_failure(&source)
        }
        other @ (MessagesChatCallError::Arguments(_)
        | MessagesChatCallError::Preparation(_)
        | MessagesChatCallError::Completion(_)
        | MessagesChatCallError::Output(_)
        | MessagesChatCallError::StreamTranslation
        | MessagesChatCallError::ResponseTranslation) => render::plain(other.to_string()),
    }
}

fn route_failure(context: &FailureContext<'_>, error: &ChatError) -> MessagesCallError {
    if let ChatError::Provider { response } = error {
        let text = from_utf8(&response.body).unwrap_or("");
        return render::failure(context.status(response.status, text));
    }
    let facts = error.failure(context.redactor);
    render::called(
        facts.status,
        facts.error_type,
        facts.param,
        error.to_string(),
    )
}

fn request_failure(source: &RequestError) -> MessagesCallError {
    match source {
        RequestError::Unsupported { name } => render::called(
            400_u16,
            "invalid_request_error".to_owned(),
            Some(name.clone()),
            source.to_string(),
        ),
        RequestError::FieldType { name } => render::called(
            400_u16,
            "invalid_request_error".to_owned(),
            Some((*name).to_owned()),
            source.to_string(),
        ),
        RequestError::Body { .. } => render::plain(source.to_string()),
    }
}
