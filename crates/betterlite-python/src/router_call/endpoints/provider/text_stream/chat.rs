use super::super::{convert, error::upstream};
use super::assembly::Pump;
use super::{
    Answer, ChatDeployment, Errors, GenericError, GenericOutcome, StreamBudget,
    TextCompletionRequest, TextSession, TextStream, internal, mid_stream_failure,
};
use betterlite_http::proxy::stream::BodyStream;
use betterlite_openai::{
    chat::{ChatRequest, deployment::Provider, execution::ChatError},
    chat_choices::stream::extract_error_from_chunk,
    stream::SseParser,
};
use betterlite_streaming::provider_chunk_decode::{
    chunk::{ProviderChunk, as_object},
    wrapper::{StreamSetup, StreamWrapper},
};
use betterlite_streaming::stream_chunk_shaping::{
    creation::system_instant,
    records::{JsonObject, JsonValue, StreamChunk, StreamOptions},
};
use futures_util::StreamExt as _;
use std::{collections::VecDeque, time::Instant};
use uuid::Uuid;

pub(super) struct Chat {
    bytes: Option<BodyStream>,
    parser: SseParser,
    events: VecDeque<Vec<u8>>,
    wrapper: StreamWrapper,
    budget: StreamBudget,
}

impl Chat {
    pub(super) async fn open(
        session: &TextSession,
        deployment: &ChatDeployment,
        request: TextCompletionRequest,
        mut stream: Box<TextStream>,
        limit: Option<f64>,
    ) -> Answer {
        let model = request.model.unwrap_or_default();
        let mut selected = deployment.clone();
        selected.provider = Provider::OpenAi {
            model: model.clone(),
        };
        selected.litellm_model = format!("openai/{model}");
        let mut options = request.optional_params;
        options.remove("max_retries");
        options.insert("messages".to_owned(), convert(&request.messages)?);
        if let Some(mut extra) = options.remove("extra_body")
            && let Some(fields) = extra.as_object_mut()
        {
            options.append(fields);
        }
        let chat: ChatRequest = convert(&options)?;
        let executor = session
            .chat_executor(&selected)
            .map_err(|error| GenericError::from(*error.0))?;
        let response = executor.stream(&selected, &chat).await.map_err(|error| {
            if let ChatError::Provider { response } = error {
                return upstream(&response, &model, &session.redactor);
            }
            internal(error)
        })?;
        let source = Self::wrap(model, &chat, response.body_stream());
        stream.duration = limit.map(|seconds| (Instant::now(), seconds));
        stream.pump = Some(Pump::Chat(Box::new(source)));
        Ok(GenericOutcome::Stream(stream))
    }

    fn wrap(model: String, request: &ChatRequest, bytes: BodyStream) -> Self {
        let setup = StreamSetup {
            model,
            stream_options: request
                .stream_options
                .as_ref()
                .map(|options| StreamOptions {
                    include_usage: options.include_usage == Some(true),
                }),
            merge_reasoning_in_choices: false,
            is_function_call: false,
            base_hidden_params: JsonObject::new(),
            repeated_chunk_limit: 100,
            now: system_instant,
            next_id: Uuid::new_v4,
        };
        Self {
            bytes: Some(bytes),
            parser: SseParser::default(),
            events: VecDeque::new(),
            wrapper: StreamWrapper::new("openai", setup),
            budget: StreamBudget::default(),
        }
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
                if let Some(raw) = as_object(&data).and_then(|row| row.get("error"))
                    && let Some((message, code)) = extract_error_from_chunk(&convert(raw)?)
                {
                    let class = errors.classify(message, Some(code), None);
                    let partial = self.wrapper.decode.complete_response.clone();
                    let caught =
                        mid_stream_failure(class, partial, first, &errors.model, Some("openai"));
                    return Err(GenericError::from(caught.class));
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
            self.events
                .extend(self.parser.push(&data).map_err(internal)?);
        }
        self.wrapper.finish().transpose().map_err(internal)
    }

    pub(super) fn history(self) -> (Vec<StreamChunk>, i64) {
        let mut shaper = self.wrapper.shaper;
        let mut rows = shaper.chunks.iter_mut().rev();
        let last = rows.find_map(|row| row.choices.first_mut());
        if let (Some(choice), Some(reason)) = (last, self.wrapper.decode.received_finish_reason) {
            choice.finish_reason = Some(reason);
        }
        (shaper.chunks, (shaper.now)().seconds)
    }
}
