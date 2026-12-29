use super::error::CompletionCallError;
use crate::call_setup::RequestMap;
use crate::call_setup::correlation::{CallOutcome, ChatStream};
use crate::call_wrapper::ports::IdSource;
use crate::completion_request::args::CompletionArgs;
use crate::completion_request::call::{PreparedCall, PreparedTimeout};
use betterlite_config::sections::mock_response::failure::MockError;
use betterlite_context::call_context::{CallContext, CallInputs};
use betterlite_core::cost::call_price::CallPriceInput;
use betterlite_core::cost::call_price::usage::{UsageView, usage_view};
use betterlite_core::cost::completion::usage::pricing::pricing_usage;
use betterlite_core::dispatch::Dispatch;
use betterlite_core::mock::chat::MAX_MOCK_CHOICES;
use betterlite_core::model_catalog_fetch::header_pairs;
use betterlite_core::operation::chat::first_message::first_message_has_content;
use betterlite_core::operation::chat::{
    ChatCall, ChatCompletionAnswer, ChatRequest as DispatchChatRequest, ChatResult,
    ChatStreamAnswer,
};
use betterlite_core::operation::{CallResult, Operation};
use betterlite_core::routes::CallType;
use betterlite_http::error::HttpError;
use betterlite_logging::fields::usage::parse::usage_from_mapping;
use betterlite_models::call_helpers::headers::{
    AdditionalHeaders, HeaderSource, process_response_headers,
};
use betterlite_models::cost_usage::modality_projection::CacheCreationTokenDetails;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::stream::SseParser;
use betterlite_streaming::stream_usage_assembly::wire::Usage;
use bytes::BufMut as _;
use futures_util::StreamExt as _;
use indexmap::IndexMap;
use rust_decimal::Decimal;
use secrecy::ExposeSecret as _;
use serde_json::Number;
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use uuid::Uuid;
impl CompletionArgs {
    pub(super) fn bounded(request: &RequestMap, limit: usize) -> Result<Self, CompletionCallError> {
        if matches!(request.get("stream"), Some(Json::Bool(true)))
            && let Some(body @ Json::Object(fields)) = request.get("mock_response")
        {
            let chunk = fields.get("model_response_stream").unwrap_or(body);
            if let Json::Object(data) = chunk
                && let Some(Json::List(choices)) = data.get("choices")
            {
                let count = u32::try_from(choices.len()).unwrap_or(u32::MAX);
                if count > MAX_MOCK_CHOICES {
                    return Err(CompletionCallError::Mock(MockError::TooManyChoices {
                        count,
                        limit: MAX_MOCK_CHOICES,
                    }));
                }
            }
            serde_json::to_writer(Vec::new().limit(limit).writer(), chunk)
                .map_err(|source| CompletionCallError::MockChunkBytes(limit, source))?;
        }
        Ok(serde_json::from_value(serde_json::to_value(request)?)?)
    }
}
pub fn args_to_map(args: &CompletionArgs) -> Result<RequestMap, CompletionCallError> {
    let encoded = serde_json::to_value(args)?;
    let mut map: RequestMap = serde_json::from_value(encoded)?;
    if let Some(key) = &args.api_key {
        map.insert(
            String::from("api_key"),
            Json::Text(key.expose_secret().to_owned()),
        );
    }
    Ok(map)
}
pub fn chat_body(call: &PreparedCall) -> Result<Vec<u8>, CompletionCallError> {
    let mut fields = IndexMap::new();
    for (name, value) in &call.options.params {
        let encoded = serde_json::to_value(value)?;
        fields.insert(name.clone(), serde_json::from_value(encoded)?);
    }
    let messages = serde_json::to_value(&call.messages)?;
    fields.insert(String::from("model"), Json::Text(call.model.clone()));
    fields.insert(String::from("messages"), serde_json::from_value(messages)?);
    fields.insert(String::from("stream"), Json::Bool(call.stream));
    Ok(serde_json::to_vec(&Json::Object(fields))?)
}
pub fn chat_operation(
    call: &PreparedCall,
    body: &[u8],
    calls: Arc<dyn ChatCall>,
    ids: &dyn IdSource,
) -> Result<Operation, CompletionCallError> {
    let request = ChatRequest::parse(body)?;
    Ok(Operation::Chat(DispatchChatRequest {
        call_id: call_id(call, ids),
        model_id: dispatch_model_id(&call.kwargs, &call.model),
        request: Box::new(request),
        first_message_has_content: first_message_has_content(body),
        calls,
        logging: None,
    }))
}
// _update_kwargs_with_deployment wrote the picked deployment's model_info, so a router attempt reaches it by id
#[must_use]
pub fn dispatch_model_id(kwargs: &JsonObject, model: &str) -> String {
    if let Some(Json::Object(info)) = kwargs.get("model_info")
        && let Some(Json::Text(id)) = info.get("id")
    {
        id.clone()
    } else {
        model.to_owned()
    }
}
#[must_use]
pub fn call_id(call: &PreparedCall, ids: &dyn IdSource) -> String {
    match call.kwargs.get("litellm_call_id") {
        Some(Json::Text(id)) => id.clone(),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => ids.next_call_id(),
    }
}
pub(crate) fn timeout_duration(timeout: &PreparedTimeout) -> Option<Duration> {
    match timeout {
        PreparedTimeout::Seconds(seconds) => Duration::try_from_secs_f64(*seconds).ok(),
        PreparedTimeout::Phases(phases) => {
            let parts = [phases.connect, phases.read, phases.write, phases.pool];
            if parts.iter().all(Option::is_none) {
                return None;
            }
            let total: f64 = parts.into_iter().flatten().sum();
            Duration::try_from_secs_f64(total).ok()
        }
    }
}
pub async fn execute(
    dispatch: &Dispatch,
    operation: Operation,
    timeout: Option<&PreparedTimeout>,
    body_bytes: usize,
) -> Result<CallOutcome, CompletionCallError> {
    let started = SystemTime::now();
    let context = CallContext::start(CallInputs {
        now: || started,
        id: Uuid::new_v4,
        deadline: timeout
            .and_then(timeout_duration)
            .and_then(|wait| started.checked_add(wait)),
        privacy: false,
    });
    let result = dispatch.execute(operation, &context).await?;
    outcome_of(result, body_bytes).await
}
async fn outcome_of(
    result: CallResult,
    body_bytes: usize,
) -> Result<CallOutcome, CompletionCallError> {
    let CallResult::Chat(chat) = result else {
        return Err(CompletionCallError::UnexpectedResult { entry: "non-chat" });
    };
    let upstream = match &chat {
        ChatResult::Completion(answer) => &answer.upstream_headers,
        ChatResult::Stream(answer) => &answer.upstream_headers,
    };
    let pairs: IndexMap<String, String> = header_pairs(upstream).into_iter().collect();
    // process_response_headers, as the provider handler hands them to the response and to the stream wrapper
    let headers = process_response_headers(HeaderSource::Upstream(&pairs));
    match chat {
        ChatResult::Completion(answer) => response_outcome(&answer, headers),
        ChatResult::Stream(answer) => stream_outcome(answer, headers, body_bytes).await,
    }
}
// the provider handler's _hidden_params: the processed response headers and the call's own time
fn response_outcome(
    answer: &ChatCompletionAnswer,
    headers: AdditionalHeaders,
) -> Result<CallOutcome, CompletionCallError> {
    let mut body: Json = serde_json::from_slice(&answer.body)?;
    if let Json::Object(fields) = &mut body {
        let millis = answer
            .upstream_time
            .as_secs_f64()
            .mul_add(1000.0_f64, 0.0_f64);
        let mut hidden = JsonObject::new();
        hidden.insert(String::from("additional_headers"), Json::Object(headers));
        let response_ms = Number::from_f64(millis).map_or(Json::Null, Json::Number);
        hidden.insert(String::from("_response_ms"), response_ms);
        if let Some(Json::Object(kept)) = fields.get_mut("_hidden_params") {
            kept.extend(hidden);
        } else {
            fields.insert(String::from("_hidden_params"), Json::Object(hidden));
        }
    }
    Ok(CallOutcome::Response(body))
}
async fn stream_outcome(
    answer: ChatStreamAnswer,
    headers: AdditionalHeaders,
    body_bytes: usize,
) -> Result<CallOutcome, CompletionCallError> {
    let mut body = answer.body;
    let mut parser = SseParser::default();
    let mut chunks = Vec::new();
    let mut received = 0_usize;
    while let Some(item) = body.next().await {
        let bytes = item?;
        received = received.saturating_add(bytes.len());
        if received > body_bytes {
            return Err(CompletionCallError::Http(HttpError::TooLarge {
                limit: body_bytes,
            }));
        }
        let events = parser.push(&bytes).map_err(|_error| {
            CompletionCallError::Http(HttpError::TooLarge { limit: body_bytes })
        })?;
        append_payloads(&mut chunks, &events)?;
    }
    let rest = parser.finish();
    append_payloads(&mut chunks, &rest)?;
    Ok(CallOutcome::ChatStream(ChatStream {
        model_response: Json::List(chunks),
        json_mode: false,
        converted_from_mock: false,
        additional_headers: headers,
    }))
}
fn append_payloads(
    chunks: &mut Vec<Json>,
    payloads: &[Vec<u8>],
) -> Result<(), CompletionCallError> {
    for payload in payloads {
        let data = payload.trim_ascii();
        if data.is_empty() || data == b"[DONE]" {
            continue;
        }
        chunks.push(serde_json::from_slice(data)?);
    }
    Ok(())
}

pub(super) fn mock_usage(usage: &Usage) -> Option<UsageView> {
    let fields = serde_json::from_value(serde_json::to_value(usage).ok()?).ok()?;
    let logged = usage_from_mapping(&fields).ok()?;
    let counts = pricing_usage(&logged).ok()?;
    let mut view = usage_view(&CallPriceInput {
        model: None,
        prompt_tokens: usage.prompt_tokens,
        completion_tokens: usage.completion_tokens,
        response_time_ms: None,
        custom_llm_provider: None,
        region_name: None,
        prompt_characters: None,
        completion_characters: None,
        cache_creation_input_tokens: usage.cache_creation_input_tokens,
        cache_read_input_tokens: usage.cache_read_input_tokens,
        custom_cost_per_token: None,
        custom_cost_per_second: None,
        number_of_queries: None,
        usage: Some(&counts),
        rerank_billed_units: None,
        call_type: CallType::Completion,
        audio_seconds: Decimal::ZERO,
        service_tier: None,
        data_residency: None,
        vertex_location: None,
        vector_response: None,
        ocr_billing: None,
        search_hidden_params: None,
        request_model: None,
        custom_model_info: None,
        server_tool_projection: None,
    })
    .ok()?;
    // The shared pricing usage has no duration buckets for cache writes.
    let prompt = usage.prompt_tokens_details.as_ref();
    let writes = prompt.and_then(|details| details.cache_creation_token_details.as_ref());
    view.extras.cache_creation_token_details = writes.map(|split| CacheCreationTokenDetails {
        ephemeral_5m_input_tokens: split.ephemeral_5m_input_tokens,
        ephemeral_1h_input_tokens: split.ephemeral_1h_input_tokens,
    });
    Some(view)
}
