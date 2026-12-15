use std::mem;

use betterlite_anthropic::response::wire::ResponseEnvelope;
use betterlite_anthropic::response::{RawResponse, ResponseRequest, transform_response};
use betterlite_anthropic::usage::ReasoningTokenCounter;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_logging::fields::response::provider_response_id;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_logging::logging_pre_post::env::{
    DebugSettings, GlobalFlags, LogRecord, LogSink, PrePostEnv,
};
use betterlite_logging::logging_privacy::request::Decision;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_success::types::{SuccessError, SuccessResult};
use betterlite_models::decisions::{Extra, Json};
use betterlite_openai::openai_base_config::Object;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use betterlite_tokenizer::engine::error::EngineError;
use http::HeaderMap;

use super::served::ServedMessage;
use super::{chat, convert, responses};
use crate::api::api_boundaries::ApiLimits;
use crate::api::response_chat_result::error::ResponseChatResultError;
use crate::api::response_chat_result::records::ModelResponse;
use crate::api::response_chat_result::transform::{
    ResponseSource, transform_response as translate,
};
use crate::api::responses_usage::is_response_api_usage;

pub(super) fn message(
    state: &mut LoggingState,
    result: SuccessResult,
) -> Result<Json, SuccessError> {
    let raw = match result {
        SuccessResult::Chat(chat) => return Ok(chat),
        SuccessResult::Chunk(body)
        | SuccessResult::Other(body)
        | SuccessResult::Embeddings(body) => body,
    };
    if let Json::Object(fields) = &raw {
        if let Some(response) = responses::terminal(fields) {
            return from_responses(state, response);
        }
        if matches!(fields.get("object"), Some(Json::Text(name)) if name == "response") {
            return from_responses(state, &raw);
        }
    }
    let initial = chat::initial(state, provider_response_id(&raw));
    if state.httpx_response.is_none() && raw == Json::Null {
        tracing::warn!(
            "LiteLLM: the anthropic_messages stream assembled no response, logging an empty one"
        );
        return chat::project(&initial).map(Json::Object);
    }
    let mut envelope = ResponseEnvelope::new(initial.id);
    transform_message(state, &raw, &mut envelope)?;
    let mut fields = chat::project(&envelope)?;
    if let Some(Json::Object(usage)) = fields.get_mut("usage")
        && let Some(Json::Object(details)) = usage.get_mut("completion_tokens_details")
    {
        details.retain(|name, _| matches!(name.as_str(), "reasoning_tokens" | "text_tokens"));
    }
    Ok(Json::Object(fields))
}

fn from_responses(state: &LoggingState, raw: &Json) -> Result<Json, SuccessError> {
    let served = provider_response_id(raw);
    let initial = chat::initial(state, served.clone());
    let mut response = match translated(state, raw, initial) {
        Ok(chat) => chat,
        Err(error) => {
            tracing::debug!(%error, "Responses translation failed for anthropic_messages logging, using usage only");
            let mut fallback = chat::initial(state, served.clone());
            if let Json::Object(fields) = raw
                && let Some(Json::Object(usage)) = fields.get("usage")
                && is_response_api_usage(&convert(usage)?)
                && let Some(normalized) = responses::chat_usage(usage)
            {
                fallback.usage = Some(convert(&normalized)?);
            }
            fallback
        }
    };
    if let Some(id) = served {
        response.id = id;
    }
    let mut fields = chat::project(&response)?;
    fields.insert(
        "_hidden_params".to_owned(),
        convert(&response.hidden_params)?,
    );
    Ok(Json::Object(fields))
}

fn translated(
    state: &LoggingState,
    raw: &Json,
    initial: ModelResponse,
) -> Result<ModelResponse, SuccessError> {
    let mut fields: Object = convert(raw)?;
    let hidden = fields.remove("_hidden_params").unwrap_or_default();
    let empty = Object::new();
    let mut response = convert(&fields)?;
    let source = ResponseSource {
        model: &state.model,
        response: &mut response,
        hidden_params: hidden.as_object().unwrap_or(&empty),
    };
    translate(source, initial, state, &ApiLimits::default()).map_err(|error| {
        // These two errors include the provider body, which must stay out of debug logs.
        let reason = match error {
            ResponseChatResultError::ResponseError { .. } => "upstream response error".to_owned(),
            ResponseChatResultError::UnknownItems { .. } => "unrecognized output items".to_owned(),
            ResponseChatResultError::RawField { .. }
            | ResponseChatResultError::HiddenHeaders
            | ResponseChatResultError::Json { .. }
            | ResponseChatResultError::Usage { .. }
            | ResponseChatResultError::Tool { .. }
            | ResponseChatResultError::History { .. }
            | ResponseChatResultError::Recovery { .. } => error.to_string(),
        };
        SuccessError::LoggedResult(reason)
    })
}

struct Quiet;
impl LogSink for Quiet {
    fn emit(&self, _record: LogRecord) {}
}

struct Reasoning;
impl ReasoningTokenCounter for Reasoning {
    type Failure = EngineError;

    fn count_reasoning_tokens(&self, text: &str) -> Result<usize, EngineError> {
        let counter = CollectedCounter::bundled().ok_or(EngineError::PoolClosed)?;
        counter.count_reasoning_tokens(text)
    }
}

fn transform_message(
    state: &mut LoggingState,
    body: &Json,
    envelope: &mut ResponseEnvelope,
) -> Result<(), SuccessError> {
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH)
        .map_err(|error| SuccessError::LoggedResult(error.to_string()))?;
    let env = PrePostEnv {
        debug: DebugSettings::default(),
        globals: GlobalFlags::default(),
        decision: Decision {
            content: true,
            key_info: true,
        },
        redactor: &redactor,
        log: &Quiet,
        input_callbacks: &[],
        sentry: None,
        logger_fn: None,
        now: state.completion_start_time.unwrap_or(state.start_time),
    };
    let (upstream, mode) = match state.httpx_response.take() {
        Some(stored) => (stored, Some(false)),
        None => {
            let served: ServedMessage = convert(body).map_err(|_error| {
                SuccessError::LoggedResult("Invalid Anthropic message".to_owned())
            })?;
            let bytes = serde_json::to_vec(&served)
                .map_err(|source| SuccessError::PayloadJson { source })?;
            (
                UpstreamResponse {
                    status: 200,
                    headers: HeaderMap::new(),
                    body: bytes,
                },
                None,
            )
        }
    };
    let outcome = run_transform(state, envelope, &upstream, mode, &env);
    state.httpx_response = mode.map(|_| upstream);
    outcome
}

fn run_transform(
    state: &mut LoggingState,
    envelope: &mut ResponseEnvelope,
    upstream: &UpstreamResponse,
    mode: Option<bool>,
    env: &PrePostEnv<'_>,
) -> Result<(), SuccessError> {
    let optional = mem::take(&mut state.optional_params);
    let request = ResponseRequest {
        messages: &[],
        optional_params: &optional,
        litellm_params: &Extra::new(),
        request_data: &Extra::new(),
        json_mode: mode,
        now: env.now.timestamp(),
        disable_add_prefix_to_prompt: false,
    };
    let raw = RawResponse {
        status: upstream.status,
        headers: &upstream.headers,
        body: &upstream.body,
    };
    // B580 reaches the parsed transform through post_call. Keep that raw body out of success callbacks.
    let details = mem::take(&mut state.model_call_details);
    let outcome = transform_response(
        envelope,
        &raw,
        &request,
        LogContext { state, env },
        &Reasoning,
    );
    state.model_call_details = details;
    state.optional_params = optional;
    outcome.map_err(|_error| {
        SuccessError::LoggedResult("Could not transform the Anthropic response".to_owned())
    })
}
