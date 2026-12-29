use super::response_usage::ResponseTokens;
use super::{Answer, GenericError, GenericOutcome, Json, error::internal, relay::Relay};
use crate::images::error::context;
use crate::moderation::{session::TextSession, text::StreamBudget};
use async_trait::async_trait;
use betterlite_config::api::responses_stream_primitives::loads_stream_duration_settings;
use betterlite_error::{
    dispatch::{DispatchInput, RawException, RawExceptionBody as ErrorBody, dispatch},
    error::{ErrorClass, class_message},
};
use betterlite_logging::payload::response::object_field;
use betterlite_models::decisions::HiddenParams;
use betterlite_openai::text_completion_execution::request::prepared::PreparedText;
use betterlite_openai::{
    chat::deployment::ChatDeployment,
    text_completion_execution::{CompletionSend, http, log::TracingCompletionLog},
    text_completion_transport::{
        error::{ErrorSource, ErrorStatus, TextCompletionError, TextCompletionFailure},
        sdk::SdkError,
        stream::{StreamState, TEXT_COMPLETION_PROVIDER, next_chunk},
    },
};
use betterlite_redact::secret::Redactor;
use betterlite_router::chat_stream_fallback::ports::mid_stream_failure;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use betterlite_sdk::router_call_contract::{GenericStream, error::FailureCause};
use betterlite_sdk::router_completion::types::{RouterError, RouterStream};
use betterlite_streaming::provider_chunk_decode::error::ProviderChunkError::{InvalidChunk, Shape};
use betterlite_streaming::stream_chunk_shaping::StreamShapeError;
use betterlite_streaming::stream_chunk_shaping::records::StreamChunk;
use betterlite_streaming::streamed_response_assembly::records::Chunk;
use betterlite_tokenizer::count::request::Message;
use std::{cell::Cell, mem, sync::Arc, time::Instant};

mod assembly;
mod duration;

const ASYNC_CREATE: &str = "AsyncCompletions.create()";
pub(super) struct Output {
    pub(super) complete: bool,
    pub(super) prompt: Option<Vec<Message>>,
    pub(super) tokens: Arc<ResponseTokens>,
}
struct Errors {
    model: String,
    redactor: Redactor,
}
impl Errors {
    fn classify(&self, text: String, status: Option<u16>, body: Option<ErrorBody>) -> ErrorClass {
        let input = DispatchInput::Raw(Box::new(RawException {
            model: self.model.clone(),
            custom_llm_provider: "openai".to_owned(),
            error_str: text,
            status_code: status,
            status_code_is_synthesized: false,
            message: None,
            body,
            exception_type: String::new(),
        }));
        dispatch(&input, &self.redactor)
    }
    fn send(&self, error: TextCompletionFailure) -> GenericError {
        let (message, status, body, headers) = match error {
            TextCompletionFailure::Wrapped(wrapped) => {
                let code = match wrapped.status {
                    ErrorStatus::Missing => Some(500),
                    ErrorStatus::Null => None,
                    ErrorStatus::Code(code) => Some(code),
                };
                let headers = wrapped.headers.map(|fields| fields.0.into_iter().collect());
                (wrapped.message, code, None, headers)
            }
            TextCompletionFailure::Raw(SdkError::Status(details)) => {
                let headers = ResponseHeaders::from(&details.headers);
                let body = ErrorBody {
                    kind: details.error_type,
                    param: details.param,
                    code: details.code,
                    message: None,
                    error: None,
                };
                (details.message, details.status, Some(body), Some(headers))
            }
            TextCompletionFailure::Raw(source) => (source.to_string(), None, None, None),
        };
        let failure = GenericError::from(self.classify(message, status, body));
        match headers {
            Some(fields) if !fields.0.is_empty() => failure.with_response_headers(fields),
            _ => failure,
        }
    }
    fn iteration(&self, error: TextCompletionError, first: bool, deployment: &str) -> GenericError {
        let details = || {
            let message = self.redactor.redact_string(&error.message);
            let provider = Some(TEXT_COMPLETION_PROVIDER.to_owned());
            let keyword = message.starts_with(ASYNC_CREATE);
            let model = if keyword { deployment } else { &self.model };
            Box::new(context(message, Some(model.to_owned()), provider))
        };
        if matches!(error.status, ErrorStatus::Code(_))
            && let ErrorSource::Sdk(source) = *error.source
        {
            return self.send(TextCompletionFailure::Raw(*source));
        }
        let malformed = matches!(error.source.as_ref(), ErrorSource::Chunk(InvalidChunk { source })
            if source.is_syntax() || source.is_eof());
        if malformed || matches!(*error.source, ErrorSource::Sdk(_)) {
            return GenericError::from(ErrorClass::Unclassified(details()));
        }
        if let ErrorSource::Chunk(Shape {
            source: StreamShapeError::Repetition { .. },
        }) = *error.source
        {
            return GenericError::from(ErrorClass::InternalServer(details()));
        }
        self.mapped(self.classify(error.message, None, None), first)
    }
    fn mapped(&self, class: ErrorClass, first: bool) -> GenericError {
        let provider = Some(TEXT_COMPLETION_PROVIDER);
        let caught = mid_stream_failure(class, String::new(), first, &self.model, provider);
        if caught.original.is_none() {
            return GenericError::from(caught.class);
        }
        let status = Some(caught.class.metadata().status_code);
        GenericError::from(self.classify(class_message(&caught.class), status, None))
    }
}

// The deployment sees the original iteration failure before the caller's exception mapping.
pub(in crate::router_call) fn caller_error(err: GenericError, redactor: &Redactor) -> GenericError {
    if let GenericError::Failed(failure) = &err
        && let FailureCause::Class(class) = &failure.cause
        && let ErrorClass::Unclassified(raw) | ErrorClass::InternalServer(raw) = class
        && raw.provider.as_deref() == Some(TEXT_COMPLETION_PROVIDER)
        && let Some(model) = &raw.model
    {
        let errors = Errors {
            model: model.clone(),
            redactor: redactor.clone(),
        };
        if matches!(class, ErrorClass::InternalServer(_)) {
            return errors.mapped(class.clone(), false);
        }
        if raw.message.starts_with(ASYNC_CREATE) {
            let mut details = raw.clone();
            details.provider = Some("openai".to_owned());
            return GenericError::from(ErrorClass::ApiConnection(details));
        }
        let mapped = errors.classify(raw.message.clone(), None, None);
        return errors.mapped(mapped, false);
    }
    err
}
pub(super) async fn open(
    session: &TextSession,
    deployment: &ChatDeployment,
    request: PreparedText,
    output: Output,
) -> Answer {
    let errors = Errors {
        model: request.request.model.clone().unwrap_or_default(),
        redactor: session.redactor.clone(),
    };
    let lazy = request.request.acompletion;
    let call = CompletionSend {
        deployment,
        request,
        streamed: true,
        redactor: &session.redactor,
        logger: &mut TracingCompletionLog,
    };
    let send = http::prepare_stream(&session.executor, call).map_err(|error| errors.send(error))?;
    let mut stream = Box::new(TextStream {
        pending: None,
        pump: None,
        duration: None,
        deployment_model: deployment.litellm_model.clone(),
        output,
        errors,
        budget: StreamBudget::default(),
        decoded: (!lazy).then(Vec::new),
        opened: false,
        exhaustion_pending: false,
        terminal: Cell::default(),
    });
    if lazy {
        let settings = loads_stream_duration_settings(&session.environment).map_err(internal)?;
        stream.pending = Some((send, settings.max_streaming_duration_seconds));
        return Ok(GenericOutcome::Stream(stream));
    }
    stream.pump = Some(send.await.map_err(|error| stream.errors.send(error))?);
    Ok(GenericOutcome::Stream(Box::new(Relay::Text(stream))))
}
pub(crate) struct Live(pub(crate) Box<dyn RouterStream>, pub(crate) Redactor);
#[async_trait]
impl RouterStream for Live {
    async fn next_chunk(&mut self) -> Result<Option<Json>, RouterError> {
        match self.0.next_chunk().await {
            Ok(Some(Json::Text(text))) => Ok(Some(serde_json::from_str(&text)?)),
            Err(mut error) => {
                error.class = caller_error(GenericError::from(error.class), &self.1).class();
                Err(error)
            }
            item => item,
        }
    }
    async fn close(&mut self) {
        self.0.close().await;
    }
    fn hidden_params(&self) -> HiddenParams {
        self.0.hidden_params()
    }
}
#[async_trait]
impl GenericStream for TextStream {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, GenericError> {
        if let Some((send, limit)) = self.pending.take() {
            self.pump = Some(send.await.map_err(|error| self.errors.send(error))?);
            self.duration = limit.map(|seconds| (Instant::now(), seconds));
        }
        self.relay_chunk().await
    }
    async fn close(&mut self) {
        self.pending = None;
        self.pump = None;
        self.exhaustion_pending = false;
    }
    fn chunks(&self) -> Option<Vec<Json>> {
        self.opened
            .then(|| self.terminal.take().into_iter().collect())
    }
    fn hidden_params(&self) -> HiddenParams {
        HiddenParams::new()
    }
    fn has_buffered_provider_output(&self) -> bool {
        false
    }
    fn messages(&self) -> Option<Vec<Json>> {
        None
    }
    fn model(&self) -> Option<String> {
        None
    }
}
pub(in crate::router_call::endpoints) struct TextStream {
    pending: Option<(http::PendingStream, Option<f64>)>,
    pump: Option<StreamState<TextCompletionError>>,
    duration: Option<(Instant, f64)>,
    deployment_model: String,
    output: Output,
    errors: Errors,
    budget: StreamBudget,
    decoded: Option<Vec<Chunk>>,
    opened: bool,
    exhaustion_pending: bool,
    pub(super) terminal: Cell<Option<Json>>,
}
impl TextStream {
    async fn read_chunk(
        &mut self,
        pump: &mut StreamState<TextCompletionError>,
    ) -> Result<Option<StreamChunk>, GenericError> {
        let first = !mem::replace(&mut self.opened, true);
        duration::check(&self.errors, self.duration)?;
        next_chunk(pump)
            .await
            .transpose()
            .map_err(|error| self.errors.iteration(error, first, &self.deployment_model))
    }

    async fn relay_chunk(&mut self) -> Result<Option<Vec<u8>>, GenericError> {
        let Some(mut pump) = self.pump.take() else {
            if mem::take(&mut self.exhaustion_pending) {
                duration::check(&self.errors, self.duration)?;
            }
            return Ok(None);
        };
        while let Some(chunk) = self.read_chunk(&mut pump).await? {
            if self.decoded.is_none() && chunk.usage.is_some() {
                return assembly::finalize(self, pump, Some(chunk)).await;
            }
            let text = assembly::encode(self, chunk)?;
            if !self.output.complete {
                self.pump = Some(pump);
                return serde_json::to_vec(&text).map(Some).map_err(internal);
            }
        }
        assembly::finalize(self, pump, None).await
    }
}
pub(in crate::router_call::endpoints) fn chat_handoff(body: &Json) -> Option<(Json, bool)> {
    let messages = object_field(body, "router_chat_messages")?.clone();
    let complete = object_field(body, "complete_response") == Some(&Json::Bool(true));
    Some((messages, complete))
}

pub(in super::super) fn prepare_chat(args: &mut RequestMap, model: String, messages: Json) {
    args.insert("messages".to_owned(), messages);
    args.insert("model".to_owned(), Json::Text(model));
    args.shift_remove("complete_response");
}
