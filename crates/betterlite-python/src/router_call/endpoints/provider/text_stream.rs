use super::{
    Answer, GenericError, GenericOutcome, Json, error::internal, relay::Relay,
    response_usage::ResponseTokens, text_reply,
};
use crate::images::error::context;
use crate::moderation::{session::TextSession, text::StreamBudget};
use betterlite_error::{
    dispatch::{DispatchInput, RawException, RawExceptionBody, dispatch},
    error::{ErrorClass, class_message},
};
use betterlite_openai::{
    chat::deployment::ChatDeployment,
    text_completion_execution::{CompletionSend, http::open_stream, log::TracingCompletionLog},
    text_completion_stream::shaped_chunk,
    text_completion_transport::{
        call::TextCompletionRequest,
        error::{ErrorSource, ErrorStatus, TextCompletionError, TextCompletionFailure},
        sdk::SdkError,
        stream::{StreamState, TEXT_COMPLETION_PROVIDER, next_chunk as read_chunk},
    },
};
use betterlite_redact::secret::Redactor;
use betterlite_router::chat_stream_fallback::ports::mid_stream_failure;
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use betterlite_sdk::router_call_contract::error::FailureCause;
use betterlite_streaming::provider_chunk_decode::error::ProviderChunkError;
use betterlite_streaming::stream_chunk_shaping::StreamShapeError;
use betterlite_streaming::streamed_response_assembly::records::Chunk;
use std::{cell::Cell, sync::Arc};

pub(super) struct Output {
    pub(super) complete: bool,
    pub(super) prompt: Option<Vec<Json>>,
    pub(super) tokens: Arc<ResponseTokens>,
}

struct Errors {
    model: String,
    redactor: Redactor,
}

impl Errors {
    fn classify(
        &self,
        error_str: String,
        status_code: Option<u16>,
        body: Option<RawExceptionBody>,
    ) -> ErrorClass {
        let input = DispatchInput::Raw(Box::new(RawException {
            model: self.model.clone(),
            custom_llm_provider: "openai".to_owned(),
            error_str,
            status_code,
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
                let body = RawExceptionBody {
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
        if let ErrorSource::Sdk(source) = *error.source {
            if matches!(error.status, ErrorStatus::Code(_)) {
                return self.send(TextCompletionFailure::Raw(*source));
            }
            let raw = context(
                self.redactor.redact_string(&error.message),
                Some(self.model.clone()),
                Some(TEXT_COMPLETION_PROVIDER.to_owned()),
            );
            return GenericError::from(ErrorClass::Unclassified(Box::new(raw)));
        }
        if let ErrorSource::Chunk(ProviderChunkError::Shape {
            source: StreamShapeError::Repetition { .. },
        }) = *error.source
        {
            let message = self.redactor.redact_string(&error.message);
            return GenericError::from(ErrorClass::InternalServer(Box::new(context(
                message,
                Some(self.model.clone()),
                Some("openai".to_owned()),
            ))));
        }
        self.mapped(error.message, first)
    }

    fn mapped(&self, message: String, first: bool) -> GenericError {
        let mapped = self.classify(message, None, None);
        let caught = mid_stream_failure(
            mapped,
            String::new(),
            first,
            &self.model,
            Some(TEXT_COMPLETION_PROVIDER),
        );
        if caught.original.is_none() {
            return GenericError::from(caught.class);
        }
        let status = Some(caught.class.metadata().status_code);
        GenericError::from(self.classify(class_message(&caught.class), status, None))
    }
}

// Only the caller sees a status inferred from a raw SDK iteration error.
pub(in crate::router_call) fn caller_error(
    error: GenericError,
    redactor: &Redactor,
) -> GenericError {
    if let GenericError::Failed(failure) = &error
        && let FailureCause::Class(ErrorClass::Unclassified(raw)) = &failure.cause
        && raw.provider.as_deref() == Some(TEXT_COMPLETION_PROVIDER)
        && let Some(model) = &raw.model
    {
        let errors = Errors {
            model: model.clone(),
            redactor: redactor.clone(),
        };
        return errors.mapped(raw.message.clone(), false);
    }
    error
}

pub(super) async fn open(
    session: &TextSession,
    deployment: &ChatDeployment,
    request: TextCompletionRequest,
    output: Output,
) -> Answer {
    let errors = Errors {
        model: request.model.clone().unwrap_or_default(),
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
