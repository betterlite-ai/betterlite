use std::collections::{BTreeMap, VecDeque};

use betterlite_error::error::details::RateLimitDetails;
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_error::rate_limit::RateLimitCategory;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::response::ChatUsage;
use betterlite_openai::stream::chunk::{Choice, Chunk, Delta, Function, ToolCall};
use betterlite_router::chat_stream_fallback::adoption::StreamItem;
use betterlite_router::chat_stream_fallback::error::ChatStreamFallbackError;
use betterlite_router::chat_stream_fallback::ports::{Launch, StreamFailure, mid_stream_failure};
use betterlite_router::fallback_observations::error_info::fallback_error_info;
use betterlite_router::router_predicates::JsonMap;

use crate::router_probes::error::OperationError;

use super::PROVIDER;
use super::wire::{
    ChunkEvent, ErrorField, FailureField, FailureKind, LaunchField, Step, UsageField,
};

// the wrapper's kwargs: the model and the router bucket the fallback walk stamps
pub(super) fn request(model: &str) -> JsonMap {
    let mut metadata = JsonObject::new();
    metadata.insert(String::from("model_group"), Json::Text(model.to_owned()));
    metadata.insert(String::from("model_group_alias"), Json::Null);
    let mut kwargs = JsonMap::new();
    kwargs.insert(String::from("model"), Json::Text(model.to_owned()));
    kwargs.insert(String::from("metadata"), Json::Object(metadata));
    kwargs
}

// the caller's messages, which the fallback request carries
pub(super) fn messages() -> Json {
    let mut message = JsonObject::new();
    message.insert(String::from("role"), Json::Text(String::from("user")));
    message.insert(String::from("content"), Json::Text(String::from("hi")));
    Json::List(vec![Json::Object(message)])
}

// one provider error in the shape LiteLLM's exception carries it
pub(super) fn failure_class(kind: FailureKind, message: &str, model: &str) -> ErrorClass {
    let context = ErrorContext {
        message: message.to_owned(),
        model: Some(model.to_owned()),
        provider: Some(PROVIDER.to_owned()),
        max_retries: None,
        num_retries: None,
        body_type: None,
        body_param: None,
        body_code: None,
    };
    match kind {
        FailureKind::RateLimit => ErrorClass::RateLimit(Box::new(RateLimitDetails {
            context,
            category: RateLimitCategory::VendorRateLimit,
            dimension: None,
            headers: BTreeMap::new(),
        })),
        FailureKind::InternalServer => ErrorClass::InternalServer(Box::new(context)),
    }
}

// the fallback walk's second launch: the probe scripts one answer, so this only guards the call
pub(super) fn exhausted(model: &str) -> StreamFailure {
    mid_stream_failure(
        failure_class(FailureKind::RateLimit, "exhausted", model),
        String::new(),
        false,
        model,
        Some(PROVIDER),
    )
}

// a provider stream's script: each step yields its chunk or fails the way LiteLLM's wrapper reports
pub(super) fn script(model: &str, steps: &[Step]) -> VecDeque<Result<StreamItem, StreamFailure>> {
    steps
        .iter()
        .map(|step| match step {
            Step::Chunk {
                role,
                content,
                tool_arguments,
                usage,
            } => Ok(StreamItem {
                chunk: chunk(
                    model,
                    role.as_deref(),
                    content.as_deref(),
                    tool_arguments.as_deref(),
                    usage.map(chat_usage),
                ),
                hidden: Some(JsonObject::new()),
            }),
            Step::Failure {
                error,
                message,
                generated_content,
                is_pre_first_chunk,
            } => Err(mid_stream_failure(
                failure_class(*error, message, model),
                generated_content.clone().unwrap_or_default(),
                is_pre_first_chunk.unwrap_or(false),
                model,
                Some(PROVIDER),
            )),
        })
        .collect()
}

fn chat_usage(usage: UsageField) -> ChatUsage {
    ChatUsage {
        prompt_tokens: usage.prompt_tokens,
        completion_tokens: usage.completion_tokens,
        total_tokens: usage.total_tokens,
        prompt_tokens_details: None,
        completion_tokens_details: None,
    }
}

// one ModelResponseStream of the reference: the delta fields the case names and its usage counts
fn chunk(
    model: &str,
    role: Option<&str>,
    content: Option<&str>,
    tool_arguments: Option<&str>,
    usage: Option<ChatUsage>,
) -> Chunk {
    let tool_calls = tool_arguments.map(|arguments| {
        vec![ToolCall {
            index: 0,
            id: Some(String::from("call-1")),
            kind: Some(String::from("function")),
            function: Some(Function {
                name: Some(String::from("lookup")),
                arguments: arguments.to_owned(),
            }),
        }]
    });
    Chunk {
        id: String::from("chatcmpl-probe"),
        object: String::from("chat.completion.chunk"),
        created: 0,
        model: model.to_owned(),
        choices: vec![Choice {
            index: 0,
            delta: Delta {
                role: role.map(str::to_owned),
                content: content.map(str::to_owned),
                tool_calls,
                ..Delta::default()
            },
            finish_reason: None,
            logprobs: None,
        }],
        usage,
        system_fingerprint: None,
        service_tier: None,
    }
}

// the event the probe reports for one streamed item: its delta and the hidden params it carries
pub(super) fn chunk_event(item: StreamItem) -> ChunkEvent {
    let delta = item
        .chunk
        .choices
        .first()
        .map_or_else(Delta::default, |choice| choice.delta.clone());
    let arguments = tool_arguments(&delta);
    ChunkEvent {
        role: delta.role,
        content: delta.content,
        tool_arguments: arguments,
        usage: item.chunk.usage.as_ref().map(usage_field),
        hidden: item.hidden.unwrap_or_default(),
    }
}

fn tool_arguments(delta: &Delta) -> Option<String> {
    let calls = delta.tool_calls.as_ref()?;
    let first = calls.first()?;
    first
        .function
        .as_ref()
        .map(|function| function.arguments.clone())
}

fn usage_field(usage: &ChatUsage) -> UsageField {
    UsageField {
        prompt_tokens: usage.prompt_tokens,
        completion_tokens: usage.completion_tokens,
        total_tokens: usage.total_tokens,
    }
}

// the error the stream ended with, read the way get_fallback_error_info reads the raised exception
pub(super) fn error_field(error: &ChatStreamFallbackError) -> Result<ErrorField, OperationError> {
    let ChatStreamFallbackError::Raised { class } = error else {
        return Err(OperationError::InvalidRequest {
            message: error.to_string(),
        });
    };
    let info = fallback_error_info(class);
    Ok(ErrorField {
        kind: info.error_type,
        code: info.code,
    })
}

pub(super) fn launch_fields(launches: &[Launch]) -> Result<Vec<LaunchField>, OperationError> {
    launches.iter().map(launch_field).collect()
}

fn launch_field(launch: &Launch) -> Result<LaunchField, OperationError> {
    let ErrorClass::MidStreamFallback(details) = &launch.failure else {
        return Err(OperationError::InvalidRequest {
            message: String::from(
                "the fallback walk started from a failure that is not mid-stream",
            ),
        });
    };
    Ok(LaunchField {
        model_group: launch.model_group.clone(),
        fallbacks: launch.fallbacks.clone(),
        context_window_fallbacks: launch.context_window_fallbacks.clone(),
        content_policy_fallbacks: launch.content_policy_fallbacks.clone(),
        include_fallback_errors: launch.include_fallback_errors,
        disable_fallbacks: launch.disable_fallbacks,
        body: body(&launch.kwargs),
        failure: FailureField {
            status_code: details.original_status.0,
            generated_content: details.generated_content.clone(),
            is_pre_first_chunk: details.is_pre_first_chunk,
            model: details.context.model.clone().unwrap_or_default(),
            provider: details.context.provider.clone().unwrap_or_default(),
        },
    })
}

// the kwargs the reference's fallback call carries, without the router's own two bookkeeping keys
const EXCLUDED: [&str; 2] = ["original_function", "litellm_trace_id"];

fn body(kwargs: &JsonMap) -> JsonObject {
    kwargs
        .iter()
        .filter(|(key, _value)| !EXCLUDED.contains(&key.as_str()))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}
