use super::error::CompletionCallError;
use crate::call_setup::RequestMap;
use crate::call_setup::correlation::{CallOutcome, ChatStream};
use crate::call_wrapper::ports::IdSource;
use crate::completion_request::args::CompletionArgs;
use crate::completion_request::call::{PreparedCall, PreparedTimeout};
use betterlite_config::sections::mock_response::failure::MockError::TooManyChoices;
use betterlite_context::call_context::{CallContext, CallInputs};
use betterlite_core::api::chat_response_stream_tools::fields::{list, object};
use betterlite_core::cost::{call_price::usage::UsageView, completion::usage::pricing};
use betterlite_core::dispatch::Dispatch;
use betterlite_core::mock::chat::{MAX_MOCK_CHOICES, Rates, stream_cost};
use betterlite_core::model_catalog_fetch::header_pairs;
use betterlite_core::operation::chat::first_message::first_message_has_content;
use betterlite_core::operation::chat::{
    ChatCall, ChatCompletionAnswer, ChatRequest as DispatchChatRequest, ChatResult,
    ChatStreamAnswer,
};
use betterlite_core::operation::{CallResult, Operation};
use betterlite_http::error::HttpError;
use betterlite_logging::fields::usage::parse::usage_from_mapping;
use betterlite_models::call_helpers::headers::{
    AdditionalHeaders, HeaderSource, process_response_headers,
};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::{billed_tokens::BilledTokenError as CostError, tiered_pricing::Scalar};
use betterlite_models::{cost_usage::CostUsage, metadata::vendor::WebSearchBillingUnit as Unit};
use betterlite_models::{source::CatalogStore as Store, token_cost::prompt_overlap::PromptExtras};
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::stream::SseParser;
use betterlite_streaming::stream_chunk_shaping::records::StreamChunk as Chunk;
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
pub(super) fn validate_mock(request: &RequestMap, bytes: usize) -> Result<(), CompletionCallError> {
    if matches!(request.get("stream"), Some(Json::Bool(true)))
        && let Some(body @ (Json::Object(_) | Json::List(_))) = request.get("mock_response")
    {
        let chunk = list(body).and_then(<[Json]>::first).unwrap_or(body);
        let choices = object(chunk).and_then(|data| list(data.get("choices")?));
        let count = choices.map_or(0, |items| u32::try_from(items.len()).unwrap_or(u32::MAX));
        let limit = MAX_MOCK_CHOICES;
        if count > limit {
            return Err(CompletionCallError::from(TooManyChoices { count, limit }));
        }
        serde_json::to_writer(Vec::new().limit(bytes).writer(), body)
            .map_err(|err| CompletionCallError::MockArgument("mock_response byte limit", err))?;
    }
    Ok(())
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
fn mock_usage(usage: &Usage) -> Option<UsageView> {
    let fields = serde_json::from_value(serde_json::to_value(usage).ok()?).ok()?;
    let counts = pricing::pricing_usage(&usage_from_mapping(&fields).ok()?).ok()?;
    let cost = CostUsage::from(&counts);
    let prompt = counts.prompt_tokens_details.unwrap_or_default();
    let details = usage.prompt_tokens_details.as_ref();
    let writes = details.and_then(|detail| detail.cache_creation_token_details.as_ref());
    let hits = details.and_then(|data| data.extra.get("cached_tokens_details"));
    let extras = PromptExtras {
        cache_write_tokens: prompt.cache_write_tokens,
        cache_creation_tokens: prompt.cache_creation_tokens,
        cache_creation_token_details: serde_json::from_value(serde_json::to_value(writes).ok()?)
            .ok()?,
        cached_tokens_details: serde_json::from_value(serde_json::to_value(hits).ok()?).ok()?,
        character_count: prompt.character_count,
        image_count: prompt.image_count,
        video_length_seconds: prompt.video_length_seconds,
        audio_length_seconds: prompt.audio_length_seconds,
        query_count: prompt.query_count,
    };
    Some(UsageView { cost, extras })
}
type Charge = Result<(), CostError>;
pub(super) fn price(usage: &mut Usage, first: &Chunk, store: Store, rates: Rates<'_>) -> Charge {
    let snapshot = store.load();
    if let Some(view) = mock_usage(usage) {
        let (mut amount, record) = stream_cost(first, &view, store, rates)?;
        if let Some(Scalar::Text(key)) = record.get("key")
            && let Some(entry) = snapshot.catalog.entries.get(key)
        {
            let terms = &entry.prices.provider_specific;
            let geo = usage.inference_geo.as_deref().map(str::to_ascii_lowercase);
            let regional = terms.us.filter(|_| geo.as_deref() == Some("us"));
            let speed = usage.speed.as_deref();
            let fast = terms.fast.filter(|_| speed == Some("fast"));
            for multiplier in [fast, regional].into_iter().flatten() {
                amount = amount.checked_mul(multiplier).ok_or(CostError::Overflow)?;
            }
            let meta = &entry.fields.metadata;
            let name = meta.litellm_provider.as_str();
            let google = name == "gemini"
                || (name.starts_with("vertex_ai") && !key.to_ascii_lowercase().contains("claude"));
            let per_query = meta.web_search_billing_unit == Some(Unit::PerQuery);
            let limit = if google && !per_query { 1 } else { i64::MAX };
            let details = usage.prompt_tokens_details.as_ref().filter(|_| google);
            let search = details.and_then(|data| data.web_search_requests);
            let tool = Option::as_ref(&usage.server_tool_use).and_then(|op| op.web_search_requests);
            let web = search.filter(|count| *count > 0).or(tool);
            let maps = details.and_then(|data| data.google_maps_grounding_requests);
            let costs = entry.prices.search_context.as_ref();
            let rate = costs.and_then(|cost| cost.search_context_size_medium);
            let maps_rate = entry.prices.values.other.google_maps_query;
            let web_price = rate.unwrap_or(Decimal::new(if google { 35 } else { 0 }, 3));
            let maps_price = maps_rate.unwrap_or(Decimal::new(if per_query { 14 } else { 25 }, 3));
            for (requests, price) in [(web, web_price), (maps, maps_price)] {
                let units = Decimal::from(requests.unwrap_or(0).clamp(0, limit));
                let fee = units.checked_mul(price).ok_or(CostError::Overflow)?;
                amount = amount.checked_add(fee).ok_or(CostError::Overflow)?;
            }
        }
        usage.cost = (amount > Decimal::ZERO).then_some(amount);
    }
    Ok(())
}
