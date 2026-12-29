mod mapping;
use super::super::fields::{http_headers, opt_text, secret_headers, text_at};
use super::super::{RequestMap, convert, error::upstream, text_options::names};
use super::{
    Answer, ChatDeployment, Errors, GenericError, GenericOutcome, StreamBudget,
    TextCompletionRequest, TextSession, TextStream, internal, mid_stream_failure,
};
use super::{Json, assembly::Pump, context, loads_stream_duration_settings, object_field};
use betterlite_context::non_default_params::filters::{
    apply_openai_param_overrides, provider_rejectable_params,
};
use betterlite_error::error::ErrorClass;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::stream::BodyStream;
use betterlite_logging::datadog_llm_obs::values::as_text;
use betterlite_models::call_helpers::drop_params::{drop_params_env_flag, normalize_drop_params};
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_openai::credentials::stream_options::apply_stream_options;
use betterlite_openai::{
    chat::execution::ChatError, chat_choices::stream::extract_error_from_chunk, stream::SseParser,
};
use betterlite_openai::{openai_base_config::Object, reasoning_models::DropParams};
use betterlite_prompts::{
    message_content::Message, message_fields::system_prompt::add_system_prompt_to_messages,
};
use betterlite_provider::api::chat_params::ChatParams;
use betterlite_streaming::provider_chunk_decode::{
    chunk::{ProviderChunk, as_object},
    wrapper::{StreamSetup, StreamWrapper},
};
use betterlite_streaming::stream_chunk_shaping::{
    creation::system_instant,
    records::{JsonObject, JsonValue, StreamChunk},
};
use futures_util::StreamExt as _;
use http::Method;
use secrecy::SecretString;
use std::{collections::VecDeque, time::Instant};
use uuid::Uuid;

pub(in crate::router_call::endpoints) struct Policy {
    organization: Option<String>,
    system: String,
    allowed: Vec<String>,
    supported: Vec<String>,
    drop_params: DropParams,
}

pub(super) fn policy(
    session: &TextSession,
    fields: &mut RequestMap,
    model: &str,
) -> Result<Policy, GenericError> {
    let system = if fields.get("supports_system_message") == Some(&Json::Bool(false)) {
        String::new()
    } else {
        opt_text(fields, "litellm_system_prompt")?.unwrap_or_default()
    };
    fields.insert("model".to_owned(), Json::Text(model.to_owned()));
    let base = fields
        .get("base_model")
        .and_then(as_text)
        .or_else(|| object_field(fields.get("model_info")?, "base_model").and_then(as_text));
    let params = ChatParams {
        resolution: &session.context(&GlobalCredentials::default()),
        cost_map: &session.model_cost.load().cost_map,
    };
    let global = normalize_drop_params(fields.get("_litellm_drop_params")).unwrap_or_else(|| {
        let value = session.environment.get("LITELLM_DROP_PARAMS");
        drop_params_env_flag(value.map(String::as_str)).enabled
    });
    let request = normalize_drop_params(fields.get("drop_params")) == Some(true);
    let supported = params.supported(model, Some("openai"), base);
    Ok(Policy {
        system,
        organization: text_at(fields, "organization")?,
        allowed: names(fields, "allowed_openai_params")?,
        supported: supported.unwrap_or_default(),
        drop_params: DropParams { global, request },
    })
}

pub(in crate::router_call::endpoints) async fn configure(
    session: &TextSession,
    policy: Policy,
    request: &mut TextCompletionRequest,
    deployment: &ChatDeployment,
) -> Result<(), GenericError> {
    let model = request.model.as_deref().unwrap_or_default();
    request.organization = policy.organization;
    let messages: Vec<Message> = convert(&request.messages)?;
    let projected = add_system_prompt_to_messages(&messages, &policy.system, true);
    request.messages = Some(convert(&projected)?);
    let drop_params = policy.drop_params;
    let input = &mut request.optional_params;
    input.remove("max_retries");
    let mut output = Object::from_iter(input.remove_entry("extra_body"));
    let unsupported = |message| {
        let details = context(message, None, Some("openai".to_owned()));
        GenericError::from(ErrorClass::UnsupportedParams(Box::new(details)))
    };
    if !drop_params.global && !drop_params.request {
        let keys = provider_rejectable_params(&convert(input)?);
        if let Some(key) = keys.into_iter().find(|key| {
            let default_count = key == "n" && input.get(key).is_some_and(|count| count == 1_i64);
            !(default_count || policy.supported.contains(key) || policy.allowed.contains(key))
        }) {
            let message = format!("openai does not support parameter {key} for model={model}");
            return Err(unsupported(message));
        }
    }
    mapping::map(session, model, drop_params, input, &mut output)
        .await
        .map_err(|error| unsupported(error.to_string()))?;
    let mut rest = convert(input)?;
    let mapped = apply_openai_param_overrides(convert(&output)?, &mut rest, &policy.allowed);
    let mut options = mapped.into_iter().collect();
    apply_stream_options(&mut options, &deployment.api_base);
    request.optional_params = convert(&options)?;
    Ok(())
}

fn outbound(
    deployment: &ChatDeployment,
    model: &str,
    request: TextCompletionRequest,
) -> Result<OutboundRequest, GenericError> {
    let mut body = request.optional_params;
    let raw = body.remove("extra_headers");
    let pairs: Vec<_> = raw.as_ref().map(convert).transpose()?.unwrap_or_default();
    let mut headers = secret_headers(pairs.into_iter().collect());
    let auth = deployment
        .credential()
        .ok_or_else(|| internal(ChatError::MissingApiKey))?;
    headers.entry("Authorization".to_owned()).or_insert(auth);
    let organization = request
        .organization
        .or_else(|| deployment.organization.clone());
    if let Some(org) = organization {
        let entry = headers.entry("OpenAI-Organization".to_owned());
        entry.or_insert_with(|| SecretString::from(org));
    }
    body.insert("model".to_owned(), convert(&model)?);
    body.insert("messages".to_owned(), convert(&request.messages)?);
    if let Some(extra) = body.remove("extra_body") {
        body.extend(convert::<Object, _>(&extra)?);
    }
    Ok(OutboundRequest {
        method: Method::POST,
        url: deployment.endpoint.clone(),
        headers: http_headers(headers)?,
        body: RequestBody::Json(serde_json::to_vec(&body).map_err(internal)?),
        deadline: deployment.timeout,
        query: Vec::new(),
    })
}

pub(super) struct Chat {
    bytes: Option<BodyStream>,
    parser: SseParser,
    events: VecDeque<Vec<u8>>,
    wrapper: StreamWrapper,
    served_tier: Option<JsonValue>,
    budget: StreamBudget,
}

impl Chat {
    pub(super) async fn open(
        session: &TextSession,
        deployment: &ChatDeployment,
        mut request: TextCompletionRequest,
        mut stream: Box<TextStream>,
        policy: Policy,
    ) -> Answer {
        configure(session, policy, &mut request, deployment).await?;
        let settings = loads_stream_duration_settings(&session.environment).map_err(internal)?;
        let limit = settings.max_streaming_duration_seconds;
        stream.output.prompt = convert(&request.messages)?;
        let model = request.model.take().unwrap_or_default();
        let options = request.optional_params.get("stream_options");
        let stream_options = options.map(convert).transpose()?;
        let wire = outbound(deployment, &model, request)?;
        let clients = &session.client.deployments;
        let client = clients.get(&deployment.model_id).unwrap_or(&session.client);
        let response = client.send_following(wire).await.map_err(internal)?;
        if !response.response.status().is_success() {
            let buffered = response.buffered(client.limits.body_bytes).await;
            let error = buffered.map_err(internal)?;
            return Err(upstream(&error, &model, &session.redactor));
        }
        stream.duration = limit.map(|seconds| (Instant::now(), seconds));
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
        stream.pump = Some(Pump::Chat(Box::new(Self {
            bytes: Some(response.body_stream()),
            parser: SseParser::default(),
            events: VecDeque::new(),
            wrapper: StreamWrapper::new("openai", setup),
            served_tier: None,
            budget: StreamBudget::default(),
        })));
        Ok(GenericOutcome::Stream(stream))
    }

    pub(super) async fn next(
        &mut self,
        errors: &Errors,
        first: bool,
    ) -> Result<Option<StreamChunk>, GenericError> {
        while let Some(bytes) = &mut self.bytes {
            if let Some(payload) = self.events.pop_front() {
                if payload.trim_ascii() == b"[DONE]" {
                    self.bytes = None;
                    break;
                }
                self.budget.charge(payload.len()).map_err(internal)?;
                let data: JsonValue = serde_json::from_slice(&payload).map_err(internal)?;
                let fields = as_object(&data);
                if let Some(raw) = fields.and_then(|row| row.get("error"))
                    && let Some((message, code)) = extract_error_from_chunk(&convert(raw)?)
                {
                    let class = errors.classify(message, Some(code), None);
                    let partial = self.wrapper.decode.complete_response.clone();
                    let caught =
                        mid_stream_failure(class, partial, first, &errors.model, Some("openai"));
                    return Err(GenericError::from(caught.class));
                }
                // A usage-only update can carry the served tier without producing a delta.
                if let Some(tier @ JsonValue::String(_)) =
                    fields.and_then(|row| row.get("service_tier"))
                {
                    self.served_tier = Some(tier.clone());
                }
                let chunk = ProviderChunk::Json(Box::new(data));
                if let Some(item) = self.wrapper.push(&chunk).map_err(internal)? {
                    return Ok(Some(item));
                }
                continue;
            }
            let Some(frame) = bytes.next().await else {
                self.bytes = None;
                break;
            };
            let data = frame.map_err(internal)?;
            let events = self.parser.push(&data).map_err(internal)?;
            self.events.extend(events);
        }
        self.wrapper.finish().transpose().map_err(internal)
    }

    pub(super) fn history(self) -> (Vec<StreamChunk>, i64) {
        let mut shaper = self.wrapper.shaper;
        if let (Some(row), Some(tier)) = (shaper.chunks.last_mut(), self.served_tier) {
            row.extra.insert("service_tier".to_owned(), tier);
        }
        let mut rows = shaper.chunks.iter_mut().rev();
        let last = rows.find_map(|row| row.choices.first_mut());
        if let (Some(choice), Some(reason)) = (last, self.wrapper.decode.received_finish_reason) {
            choice.finish_reason = Some(reason);
        }
        (shaper.chunks, (shaper.now)().seconds)
    }
}
