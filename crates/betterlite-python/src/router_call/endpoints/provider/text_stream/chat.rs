use super::super::fields::{http_headers, secret_headers};
use super::super::{convert, error::upstream};
use super::{
    Answer, ChatDeployment, Errors, GenericError, GenericOutcome, StreamBudget,
    TextCompletionRequest, TextSession, TextStream, internal, mid_stream_failure,
};
use super::{assembly::Pump, duration};
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::stream::BodyStream;
use betterlite_openai::{
    chat::execution::ChatError,
    chat_choices::stream::extract_error_from_chunk,
    credentials::stream_options::apply_stream_options,
    openai_base_config::{ConfigFamily, Headers, Object, OpenAiConfig, OpenAiSettings},
    stream::SseParser,
};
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

fn outbound(
    session: &TextSession,
    deployment: &ChatDeployment,
    model: &str,
    request: TextCompletionRequest,
) -> Result<OutboundRequest, GenericError> {
    let mut options = request.optional_params;
    let raw = options.remove("extra_headers");
    let pairs: Vec<_> = raw.as_ref().map(convert).transpose()?.unwrap_or_default();
    let mut headers = secret_headers(pairs.into_iter().collect());
    let auth = deployment
        .credential()
        .ok_or_else(|| internal(ChatError::MissingApiKey))?;
    headers.entry("Authorization".to_owned()).or_insert(auth);
    if let Some(org) = &deployment.organization {
        headers
            .entry("OpenAI-Organization".to_owned())
            .or_insert_with(|| SecretString::from(org.clone()));
    }
    let config = OpenAiConfig {
        family: ConfigFamily::OpenAi,
        api_key: None,
        headers: Headers::new(),
        settings: OpenAiSettings::default(),
    };
    let mut mapped = Object::new();
    options.remove("max_retries");
    config.map_params(model, &options, &mut mapped, &session.capabilities);
    let mut params = convert(&mapped)?;
    apply_stream_options(&mut params, deployment.endpoint.as_str());
    let messages = convert(&request.messages)?;
    let mut body = config.request_body(model, messages, &convert(&params)?);
    if let Some(mut extra) = options.remove("extra_body")
        && let Some(fields) = extra.as_object_mut()
    {
        body.append(fields);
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
        let wire = outbound(session, deployment, &model, request)?;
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
