use super::super::fields::{http_headers, secret_headers};
use super::super::{RequestMap, convert, error::upstream, text_options::names};
use super::{
    Answer, ChatDeployment, Errors, GenericError, GenericOutcome, StreamBudget,
    TextCompletionRequest, TextSession, TextStream, internal, mid_stream_failure,
};
use super::{assembly::Pump, context, duration};
use betterlite_context::non_default_params::{
    Params,
    filters::{apply_openai_param_overrides, provider_rejectable_params},
};
use betterlite_error::error::ErrorClass;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::stream::BodyStream;
use betterlite_models::call_helpers::drop_params::{drop_params_env_flag, normalize_drop_params};
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_openai::credentials::stream_options::apply_stream_options;
use betterlite_openai::openai_base_config::{ModelFamily, Object, model_family};
use betterlite_openai::{
    chat::execution::ChatError, chat_choices::stream::extract_error_from_chunk, stream::SseParser,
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

pub(in super::super) fn configure(
    session: &TextSession,
    fields: &RequestMap,
    request: &mut TextCompletionRequest,
    api_base: &str,
) -> Result<(), GenericError> {
    let model = request.model.as_deref().unwrap_or_default();
    let policy = ChatParams {
        resolution: &session.context(&GlobalCredentials::default()),
        cost_map: &session.model_cost.load().cost_map,
    };
    let names_for_model = policy.supported(model, Some("openai"), None);
    let supported = names_for_model.unwrap_or_default();
    let allowed = names(fields, "allowed_openai_params")?;
    let global = normalize_drop_params(fields.get("_litellm_drop_params")).unwrap_or_else(|| {
        let value = session.environment.get("LITELLM_DROP_PARAMS");
        drop_params_env_flag(value.map(String::as_str)).enabled
    });
    let mut input: Params = convert(&request.optional_params)?;
    input.remove("max_retries");
    let keys = provider_rejectable_params(&input);
    let mut extra = input
        .extract_if(.., |key, _| keys.contains(key) && !supported.contains(key))
        .collect::<Params>();
    if !global
        && normalize_drop_params(fields.get("drop_params")) != Some(true)
        && let Some(key) = extra.keys().find(|key| !allowed.contains(key))
    {
        let message = format!("openai does not support parameter {key} for model={model}");
        let details = Box::new(context(message, None, Some("openai".to_owned())));
        return Err(GenericError::from(ErrorClass::UnsupportedParams(details)));
    }
    let family = model_family(model, &session.capabilities);
    if matches!(family, ModelFamily::OSeries | ModelFamily::GptReasoning)
        && let Some(limit) = input.remove("max_tokens")
    {
        let key = "max_completion_tokens".to_owned();
        input.entry(key).or_insert(limit);
    }
    let mapped = apply_openai_param_overrides(input, &mut extra, &allowed);
    let mut options = mapped.into_iter().collect();
    apply_stream_options(&mut options, api_base);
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
    if let Some(org) = request.organization {
        headers
            .entry("OpenAI-Organization".to_owned())
            .or_insert_with(|| SecretString::from(org));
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
    ) -> Answer {
        let limit = duration::limit(session)?;
        let model = request.model.take().unwrap_or_default();
        let options = &request.optional_params;
        let stream_options = options.get("stream_options").map(convert).transpose()?;
        let wire = outbound(deployment, &model, request)?;
        let clients = &session.client.deployments;
        let client = clients.get(&deployment.model_id).unwrap_or(&session.client);
        let response = client.send_following(wire).await.map_err(internal)?;
        if !response.response.status().is_success() {
            let error = response
                .buffered(client.limits.body_bytes)
                .await
                .map_err(internal)?;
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
