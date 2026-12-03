use std::sync::Arc;

use self::failure::chat_failure;
use super::chat::{ChatCallContext, GatewayChatCompletion};
use super::chunk_source::GatewayChunkSource;
use super::context::GatewayPolyfill;
use super::host::{self, GatewayHost};
use super::policies::{
    GatewayBridge, GatewayBridgeCapabilities, GatewayMetadata, GatewayParameters,
};
use super::{GatewayParts, render};
use crate::messages_call::MessagesCallError;
use async_trait::async_trait;
use betterlite_anthropic::stream_state::state::UuidV4;
use betterlite_core::api::messages_chat_call::ANTHROPIC_ADAPTER;
use betterlite_core::api::messages_chat_call::handler::messages_handler;
use betterlite_core::api::messages_chat_call::records::{
    ChatCallOutcome, MessagesChatArguments, MessagesChatCall, MessagesChatDeps,
    MessagesChatPolicies, ReasoningPolicies,
};
use betterlite_core::api::messages_chat_call::seams::OutputTranslation;
use betterlite_core::api::messages_chat_output::output::MessageResponse;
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
use betterlite_core::cost::completion::lookup::NoHfConfig;
use betterlite_models::decisions::Json;
use betterlite_models::model_capability_predicates::CapabilityEnvironment;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_metadata_resolution::dynamic::NoDynamicMetadata;
use betterlite_provider::api::messages_native_prepare::anthropic_send::failure::FailureContext;

mod failure;
pub(super) async fn chat_entry(
    parts: &GatewayParts,
    host: &GatewayHost,
    call: MessagesForwardCall,
) -> Result<MessagesEntryResult, MessagesCallError> {
    let (shared_chat, polyfill) = ports(parts)?;
    execute_chat_bridge(parts, host, call, shared_chat, polyfill).await
}

async fn execute_chat_bridge(
    parts: &GatewayParts,
    host: &GatewayHost,
    call: MessagesForwardCall,
    shared_chat: &GatewayChatCompletion,
    polyfill: &GatewayPolyfill,
) -> Result<MessagesEntryResult, MessagesCallError> {
    let chat = GatewayChatCompletion {
        calls: Arc::clone(&shared_chat.calls),
        context: Some(ChatCallContext {
            api_key: call.api_key.clone(),
        }),
    };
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
        completion: &chat,
    };
    let mut keys = ModelCostKeys::default();
    let resolution = host::resolution(&host.anthropic);
    let mut environment = host::capabilities(&host.anthropic, &mut keys, &resolution);
    dispatch_chat(&mut message_call, &deps, &mut environment, &context).await
}

async fn dispatch_chat(
    message_call: &mut MessagesChatCall<'_>,
    deps: &MessagesChatDeps<'_, GatewayChatCompletion, GatewayPolyfill>,
    environment: &mut CapabilityEnvironment<'_, NoDynamicMetadata, NoHfConfig>,
    context: &FailureContext<'_>,
) -> Result<MessagesEntryResult, MessagesCallError> {
    let outcome = messages_handler(message_call, deps, &ANTHROPIC_ADAPTER, environment, UuidV4)
        .await
        .map_err(|error| chat_failure(context, error))?;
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
