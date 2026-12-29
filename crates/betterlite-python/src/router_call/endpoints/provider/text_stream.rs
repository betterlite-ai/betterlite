use super::{
    Answer, GenericError, GenericOutcome, Json, error::internal, relay::Relay,
    response_usage::ResponseTokens, text_reply,
};
use crate::images::error::context;
use crate::moderation::{session::TextSession, text::StreamBudget};
use betterlite_error::{
    dispatch::{DispatchInput, RawException, RawExceptionBody as ErrorBody, dispatch},
    error::{ErrorClass, class_message},
};
use betterlite_openai::text_completion_execution::request::prepared::PreparedText;
use betterlite_openai::{
    chat::deployment::ChatDeployment,
    text_completion_execution::{CompletionSend, http::open_stream, log::TracingCompletionLog},
    text_completion_stream::shaped_chunk,
    text_completion_transport::{
        error::{ErrorSource, ErrorStatus, TextCompletionError, TextCompletionFailure},
        sdk::SdkError,
        stream::{StreamState, TEXT_COMPLETION_PROVIDER, next_chunk as read_chunk},
    },
};
use betterlite_redact::secret::Redactor;
use betterlite_router::chat_stream_fallback::ports::mid_stream_failure;
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use betterlite_sdk::router_call_contract::error::FailureCause;
use betterlite_streaming::provider_chunk_decode::error::ProviderChunkError::{InvalidChunk, Shape};
use betterlite_streaming::stream_chunk_shaping::StreamShapeError;
use betterlite_streaming::streamed_response_assembly::records::Chunk;
use betterlite_tokenizer::count::request::Message;
use std::{cell::Cell, sync::Arc};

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

    fn iteration(&self, error: TextCompletionError, first: bool) -> GenericError {
        let details = || {
            let message = self.redactor.redact_string(&error.message);
            let provider = Some(TEXT_COMPLETION_PROVIDER.to_owned());
            Box::new(context(message, Some(self.model.clone()), provider))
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
    let call = CompletionSend {
        deployment,
        request,
        streamed: true,
        redactor: &session.redactor,
        logger: &mut TracingCompletionLog,
    };
    let pump = open_stream(&session.executor, call)
        .await
        .map_err(|error| errors.send(error))?;
    let stream = TextStream {
        pump: Some(pump),
        output,
        errors,
        budget: StreamBudget::default(),
        decoded: Vec::new(),
        terminal: Cell::default(),
    };
    let relay = Relay::Text(Box::new(stream));
    Ok(GenericOutcome::Stream(Box::new(relay)))
}

pub(in crate::router_call::endpoints) struct TextStream {
    pump: Option<StreamState<TextCompletionError>>,
    output: Output,
    errors: Errors,
    budget: StreamBudget,
    decoded: Vec<Chunk>,
    pub(super) terminal: Cell<Option<Json>>,
}

impl TextStream {
    pub(super) async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, GenericError> {
        let Some(mut pump) = self.pump.take() else {
            return Ok(None);
        };
        while let Some(item) = read_chunk(&mut pump).await {
            let chunk =
                item.map_err(|error| self.errors.iteration(error, self.decoded.is_empty()))?;
            let shaped = shaped_chunk(chunk, "").map_err(internal)?;
            let text = serde_json::to_string(&shaped).map_err(internal)?;
            self.budget.charge(text.len()).map_err(internal)?;
            self.decoded
                .push(serde_json::from_str(&text).map_err(internal)?);
            if !self.output.complete {
                self.pump = Some(pump);
                return serde_json::to_vec(&text).map(Some).map_err(internal);
            }
        }
        let usage = pump.usage();
        let answer =
            text_reply::from_buffer(&mut self.decoded, &self.output, usage.as_ref()).await?;
        let result = self.output.complete.then(|| serde_json::to_vec(&answer));
        self.terminal.set(Some(answer));
        result.transpose().map_err(internal)
    }
}
