mod mapping;
use super::super::fields::{http_headers, opt_text, text_at};
use super::super::{RequestMap, convert, error::upstream, text_options::names};
use super::{Answer, ChatDeployment, ErrorBody, ErrorClass, Errors, GenericError, GenericOutcome};
use super::{Json, StreamBudget, assembly, context, loads_stream_duration_settings, object_field};
use super::{PreparedText, TextSession, TextStream, internal, mid_stream_failure};
use crate::moderation::text::global_drop;
use crate::router_call::streams::{TextFailure, masked};
use betterlite_context::non_default_params::filters;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::stream::BodyStream;
use betterlite_logging::datadog_llm_obs::values::as_text;
use betterlite_models::call_helpers::drop_params::normalize_drop_params;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_openai::chat::{ChatMessage, execution::ChatError};
use betterlite_openai::chat_choices::stream::extract_error_from_chunk;
use betterlite_openai::chat_content::{ChatContent, Mode, RefuseDownloads};
use betterlite_openai::credentials::stream_options::apply_stream_options;
use betterlite_openai::reasoning_models::DropParams;
use betterlite_openai::text_completion_execution::http::headers::Headers;
use betterlite_openai::text_completion_transport::call::TextCompletionRequest;
use betterlite_openai::{openai_base_config::Object, stream::SseParser};
use betterlite_prompts::message_content::Message;
use betterlite_prompts::message_fields::system_prompt::add_system_prompt_to_messages;
use betterlite_provider::api::chat_params::ChatParams;
use betterlite_streaming::provider_chunk_decode::chunk::ProviderChunk;
use betterlite_streaming::provider_chunk_decode::wrapper::{StreamSetup, StreamWrapper};
use betterlite_streaming::stream_chunk_shaping::creation::system_instant;
use betterlite_streaming::stream_chunk_shaping::records::StreamChunk as Chunk;
use betterlite_streaming::stream_chunk_shaping::records::{JsonObject, JsonValue, StreamOptions};
use futures_util::StreamExt as _;
use http::Method;
use secrecy::SecretString;
use std::collections::{BTreeMap, VecDeque};
use std::{sync::PoisonError, time::Instant};
use uuid::Uuid;
type Checked<T> = Result<T, GenericError>;
pub(in crate::router_call::endpoints) struct Policy {
    organization: Option<String>,
    system: String,
    allowed: Vec<String>,
    supported: Vec<String>,
    drop_params: DropParams,
    options: Option<StreamOptions>,
}
pub(super) fn policy(session: &TextSession, args: &mut RequestMap, model: &str) -> Checked<Policy> {
    let system = if args.get("supports_system_message") == Some(&Json::Bool(false)) {
        String::new()
    } else {
        opt_text(args, "litellm_system_prompt")?.unwrap_or_default()
    };
    args.insert("model".to_owned(), Json::Text(model.to_owned()));
    let top = args.get("base_model").and_then(as_text);
    let base =
        top.or_else(|| object_field(args.get("model_info")?, "base_model").and_then(as_text));
    let params = ChatParams {
        resolution: &session.context(&GlobalCredentials::default()),
        cost_map: &session.model_cost.load().cost_map,
    };
    let global = global_drop(session, args.get("_litellm_drop_params"));
    let request = normalize_drop_params(args.get("drop_params")) == Some(true);
    let supported = params.supported(model, Some("openai"), base);
    Ok(Policy {
        system,
        organization: text_at(args, "organization")?,
        allowed: names(args, "allowed_openai_params")?,
        supported: supported.unwrap_or_default(),
        drop_params: DropParams { global, request },
        options: convert(&args.get("stream_options"))?,
    })
}
pub(in crate::router_call::endpoints) async fn configure(
    session: &TextSession,
    policy: Policy,
    request: &mut TextCompletionRequest,
    deployment: &ChatDeployment,
) -> Checked<(Vec<ChatMessage>, Option<StreamOptions>)> {
    let model = request.model.as_deref().unwrap_or_default();
    request.organization = policy.organization;
    let messages: Vec<Message> = convert(&request.messages)?;
    let projected = add_system_prompt_to_messages(&messages, &policy.system, true);
    let mut chat = convert(&projected)?;
    let drop_params = policy.drop_params;
    let input = &mut request.optional_params;
    let mut output = Object::from_iter(input.remove_entry("extra_body"));
    let unsupported = |message| {
        let details = context(message, None, Some("openai".to_owned()));
        GenericError::from(ErrorClass::UnsupportedParams(Box::new(details)))
    };
    if !drop_params.global && !drop_params.request {
        let keys = filters::provider_rejectable_params(&convert(input)?);
        if let Some(key) = keys.into_iter().find(|key| {
            let default_count = key == "n" && input.get(key).is_some_and(|count| count == 1_i64);
            !(default_count || policy.supported.contains(key) || policy.allowed.contains(key))
        }) {
            let message = format!("openai does not support parameter {key} for model={model}");
            return Err(unsupported(message));
        }
    }
    mapping::map(session, model, drop_params, (input, &mut output), &mut chat)
        .await
        .map_err(|error| unsupported(error.to_string()))?;
    let mut rest = convert(input)?;
    let allow = &policy.allowed;
    let mapped = filters::apply_openai_param_overrides(convert(&output)?, &mut rest, allow);
    let mut options = mapped.into_iter().collect();
    apply_stream_options(&mut options, &deployment.api_base);
    request.optional_params = convert(&options)?;
    let outgoing: Option<StreamOptions> = convert(&options.get("stream_options"))?;
    Ok((chat, outgoing.or(policy.options)))
}
fn outbound(
    session: &TextSession,
    deployment: &ChatDeployment,
    model: &str,
    messages: &[ChatMessage],
    prepared: PreparedText,
) -> Checked<OutboundRequest> {
    let request = prepared.request;
    let content = ChatContent {
        model,
        messages,
        optional_params: &convert(&request.optional_params)?,
        provider: Some("openai"),
        api_base: Some(&deployment.api_base),
        global_api_base: None,
        openai_system_messages_first: false,
        environment: &session.environment,
        downloads: &RefuseDownloads,
    };
    let transformed = content.transform(Mode::Sync).map_err(internal)?;
    let mut body: Object = convert(&transformed.to_body().map_err(internal)?)?;
    let headers = request_headers(prepared.headers, deployment, request.organization)?;
    if let Some(extra) = body.remove("extra_body") {
        body.extend(convert::<Object, _>(&extra)?);
    }
    Ok(OutboundRequest {
        method: Method::POST,
        url: deployment.endpoint.clone(),
        headers,
        body: RequestBody::Json(serde_json::to_vec(&body).map_err(internal)?),
        deadline: deployment.timeout,
        query: Vec::new(),
    })
}
fn request_headers(
    extras: Headers,
    deployment: &ChatDeployment,
    organization: Option<String>,
) -> Checked<http::HeaderMap> {
    let mut headers: BTreeMap<_, _> = extras
        .into_iter()
        .map(|(name, value)| (name, value.0))
        .collect();
    let credential = deployment.credential();
    let auth = credential.ok_or_else(|| internal(ChatError::MissingApiKey))?;
    headers.entry("Authorization".to_owned()).or_insert(auth);
    if let Some(org) = organization.or_else(|| deployment.organization.clone()) {
        let entry = headers.entry("OpenAI-Organization".to_owned());
        entry.or_insert_with(|| SecretString::from(org));
    }
    http_headers(headers)
}
#[derive(serde::Deserialize)]
struct SseError {
    #[serde(rename = "type")]
    kind: Option<String>,
    param: Option<String>,
    code: Option<Json>,
    message: Option<String>,
}
pub(super) struct Chat {
    bytes: Option<BodyStream>,
    parser: SseParser,
    events: VecDeque<Vec<u8>>,
    wrapper: StreamWrapper,
    budget: StreamBudget,
}
fn wrapper(model: String, stream_options: Option<StreamOptions>) -> StreamWrapper {
    let setup = StreamSetup {
        model,
        stream_options,
        merge_reasoning_in_choices: false,
        is_function_call: false,
        base_hidden_params: JsonObject::new(),
        repeated_chunk_limit: 100,
        now: system_instant,
        next_id: Uuid::new_v4,
    };
    StreamWrapper::new("openai", setup)
}
type Reason = (String, Option<ErrorBody>, Option<Json>);
fn failed(errors: &Errors, first: bool, state: &StreamWrapper, reason: Reason) -> GenericError {
    let (message, body, sent) = reason;
    let class = errors.classify(message, None, body);
    let partial = state.decode.complete_response.clone();
    let caught = mid_stream_failure(class, partial, first, &errors.model, Some("openai"));
    let cause = caught.original;
    let stash = &errors.failure;
    *stash.lock().unwrap_or_else(PoisonError::into_inner) = Some(TextFailure { cause, body: sent });
    GenericError::from(caught.class)
}
const SDK_ERROR: &str = "An error occurred during streaming";
fn sse_error(raw: &JsonValue, errors: &Errors) -> Checked<Option<Reason>> {
    let sent = masked(convert(raw)?, &errors.redactor);
    let msg = object_field(&sent, "message").and_then(as_text);
    let message = msg.filter(|text| !text.is_empty()).unwrap_or(SDK_ERROR);
    let found = extract_error_from_chunk(&convert(&sent)?).map(|_| message.to_owned());
    let body = convert::<SseError, _>(&sent).ok().map(|decoded| ErrorBody {
        kind: decoded.kind,
        param: decoded.param,
        code: decoded.code.as_ref().and_then(as_text).map(str::to_owned),
        message: decoded.message,
        error: None,
    });
    Ok(found.map(|raised| (raised, body, Some(sent))))
}
fn remember_content(stream: &mut StreamWrapper, chunk: &Chunk) {
    let choice = chunk.choices.first();
    let content = choice.and_then(|row| row.delta.content.as_deref());
    stream.decode.complete_response.extend(content);
}
impl Chat {
    pub(super) async fn open(
        session: &TextSession,
        deployment: &ChatDeployment,
        mut prepared: PreparedText,
        mut stream: Box<TextStream>,
        policy: Policy,
    ) -> Answer {
        let request = &mut prepared.request;
        let (chat, stream_options) = configure(session, policy, request, deployment).await?;
        let settings = loads_stream_duration_settings(&session.environment).map_err(internal)?;
        let limit = settings.max_streaming_duration_seconds;
        stream.output.prompt = Some(convert(&chat)?);
        let model = request.model.take().unwrap_or_default();
        let wire = outbound(session, deployment, &model, &chat, prepared)?;
        let clients = &session.client.deployments;
        let client = clients.get(&deployment.model_id).unwrap_or(&session.client);
        let response = client.send_following(wire).await.map_err(internal)?;
        if !response.response.status().is_success() {
            let buffered = response.buffered(client.limits.body_bytes).await;
            let error = buffered.map_err(internal)?;
            return Err(upstream(&error, &model, &session.redactor));
        }
        stream.duration = limit.map(|seconds| (Instant::now(), seconds));
        stream.pump = Some(assembly::Pump::Chat(Box::new(Self {
            bytes: Some(response.body_stream()),
            parser: SseParser::default(),
            events: VecDeque::new(),
            wrapper: wrapper(model, stream_options),
            budget: StreamBudget::default(),
        })));
        Ok(GenericOutcome::Stream(stream))
    }
    pub(super) async fn next(&mut self, errors: &Errors, first: bool) -> Checked<Option<Chunk>> {
        let stream = &mut self.wrapper;
        let fail = |text, state: &StreamWrapper| failed(errors, first, state, (text, None, None));
        while let Some(bytes) = &mut self.bytes {
            if self.events.is_empty()
                && let Some(frame) = bytes.next().await
            {
                let events = self.parser.push(&frame.map_err(internal)?);
                let parsed = events.map_err(|error| fail(error.to_string(), stream))?;
                self.events.extend(parsed);
                continue;
            }
            let event = self.events.pop_front();
            let Some(payload) = event.filter(|data| data.trim_ascii() != b"[DONE]") else {
                self.bytes = None;
                break;
            };
            self.budget.charge(payload.len()).map_err(internal)?;
            let fields = serde_json::from_slice::<JsonObject>(&payload)
                .map_err(|error| fail(error.to_string(), stream))?;
            if let Some(raw) = fields.get("error")
                && let Some(reason) = sse_error(raw, errors)?
            {
                return Err(failed(errors, first, stream, reason));
            }
            let chunk = ProviderChunk::Json(Box::new(JsonValue::Object(fields)));
            let shaped = stream.push(&chunk);
            if let Some(item) = shaped.map_err(|error| fail(error.to_string(), stream))? {
                remember_content(stream, &item);
                return Ok(Some(item));
            }
        }
        let end = stream.finish().transpose();
        end.map_err(|error| fail(error.to_string(), stream))
    }
    pub(super) fn history(self) -> (Vec<Chunk>, i64) {
        let mut shaper = self.wrapper.shaper;
        let mut rows = shaper.chunks.iter_mut().rev();
        let last = rows.find_map(|row| row.choices.first_mut());
        if let (Some(choice), Some(reason)) = (last, self.wrapper.decode.received_finish_reason) {
            choice.finish_reason = Some(reason);
        }
        (shaper.chunks, (shaper.now)().seconds)
    }
}
