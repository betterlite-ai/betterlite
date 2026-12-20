use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_context::call_context::{CallContext, CallState};
use betterlite_error::dispatch::{DispatchInput, RawException, dispatch};
use betterlite_error::error::ErrorClass;
use betterlite_http::interactions::base::Params;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_openai::api::responses_event_records::records::ResponsesAPIStreamingResponse as UpstreamEvent;
use betterlite_openai::api::responses_objects::ResponsesApiResponse;
use betterlite_redact::secret::Redactor;
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::Number;

use crate::api::interactions::create::error::OperationFailure;
use crate::api::responses_handler::operation::{AsyncResponsesOperation, ResponsesOperation};
use crate::api::responses_handler::streams::{
    AsyncResponsesAnswer, AsyncResponsesEventStream, ResponsesAnswer, SyncResponsesAnswer,
    SyncResponsesEventStream,
};
use crate::api::responses_transform::request::ResponsesRequest;

pub(super) const RESPONSES_BODY: &str = r#"{
    "id": "resp_1", "created_at": 1700000000, "model": "resp-model", "status": "completed",
    "output": [{"type": "message", "id": "msg_1", "status": "completed", "role": "assistant",
        "content": [{"type": "output_text", "text": "hello", "annotations": []}]}],
    "usage": {"input_tokens": 7, "output_tokens": 3, "total_tokens": 10}
}"#;

pub(super) const RESPONSES_POLLABLE_BODY: &str = r#"{
    "id": "resp_poll", "created_at": 1700000000, "model": "resp-model", "status": "in_progress",
    "output": []
}"#;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Plan {
    Complete(&'static str),
    Stream,
    Fail(&'static str),
    Mapped(ErrorClass),
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub(super) enum OperationError {
    #[error("{0}")]
    Refused(String),
    #[error("classified operation failure")]
    Classified(ErrorClass),
}

impl OperationFailure for OperationError {
    fn operation_class(
        &self,
        provider: &str,
        model: &str,
        redactor: &Redactor,
        _credential: Option<&SecretString>,
    ) -> ErrorClass {
        match self {
            Self::Refused(message) => {
                let raw = RawException {
                    model: model.to_owned(),
                    custom_llm_provider: provider.to_owned(),
                    error_str: message.clone(),
                    status_code: None,
                    status_code_is_synthesized: false,
                    message: Some(message.clone()),
                    body: None,
                    exception_type: String::from("ValueError"),
                };
                dispatch(&DispatchInput::Raw(Box::new(raw)), redactor)
            }
            Self::Classified(class) => class.clone(),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct RecordedRequest {
    pub(super) model: String,
    pub(super) input: Option<JsonValue>,
    pub(super) instructions: Option<String>,
    pub(super) tools: Option<JsonValue>,
    pub(super) temperature: Option<Number>,
    pub(super) top_p: Option<Number>,
    pub(super) max_output_tokens: Option<i64>,
    pub(super) stream: Option<bool>,
    pub(super) store: Option<bool>,
    pub(super) metadata: Option<JsonValue>,
    pub(super) user: Option<String>,
    pub(super) api_key: Option<String>,
    pub(super) passthrough: Params,
}

impl From<&ResponsesRequest> for RecordedRequest {
    fn from(request: &ResponsesRequest) -> Self {
        Self {
            model: request.model.clone(),
            input: request.input.clone(),
            instructions: request.instructions.clone(),
            tools: request.tools.clone(),
            temperature: request.temperature.clone(),
            top_p: request.top_p.clone(),
            max_output_tokens: request.max_output_tokens,
            stream: request.stream,
            store: request.store,
            metadata: request.metadata.clone(),
            user: request.user.clone(),
            api_key: request
                .api_key
                .as_ref()
                .map(|key| key.expose_secret().to_owned()),
            passthrough: request.passthrough.clone(),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct OperationCall {
    pub(super) asynchronous: bool,
    pub(super) context: String,
    pub(super) request: RecordedRequest,
}

pub(super) struct Operation {
    sync_plan: Mutex<Plan>,
    async_plan: Mutex<Plan>,
    calls: Mutex<Vec<OperationCall>>,
}

enum PlannedAnswer {
    Complete(Box<ResponsesApiResponse>),
    Stream,
}

impl Operation {
    #[must_use]
    pub(super) const fn new() -> Self {
        Self {
            sync_plan: Mutex::new(Plan::Complete(RESPONSES_BODY)),
            async_plan: Mutex::new(Plan::Complete(RESPONSES_BODY)),
            calls: Mutex::new(Vec::new()),
        }
    }

    #[must_use]
    pub(super) fn with_sync(mut self, plan: Plan) -> Self {
        self.sync_plan = Mutex::new(plan);
        self
    }

    #[must_use]
    pub(super) fn with_async(mut self, plan: Plan) -> Self {
        self.async_plan = Mutex::new(plan);
        self
    }

    #[must_use]
    pub(super) fn calls(&self) -> Vec<OperationCall> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn record(&self, asynchronous: bool, context: String, request: &ResponsesRequest) {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(OperationCall {
                asynchronous,
                context,
                request: RecordedRequest::from(request),
            });
    }

    fn plan(&self, asynchronous: bool) -> Plan {
        let held = if asynchronous {
            &self.async_plan
        } else {
            &self.sync_plan
        };
        held.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    fn execute(
        &self,
        asynchronous: bool,
        request: &ResponsesRequest,
        context: String,
    ) -> Result<PlannedAnswer, OperationError> {
        self.record(asynchronous, context, request);
        match self.plan(asynchronous) {
            Plan::Complete(body) => Ok(PlannedAnswer::Complete(complete_response(body))),
            Plan::Stream => Ok(PlannedAnswer::Stream),
            Plan::Fail(message) => Err(OperationError::Refused(message.to_owned())),
            Plan::Mapped(class) => Err(OperationError::Classified(class)),
        }
    }
}

fn complete_response(body: &str) -> Box<ResponsesApiResponse> {
    Box::new(serde_json::from_str(body).expect("the responses fixture parses"))
}

fn sync_answer(planned: PlannedAnswer) -> SyncResponsesAnswer<OperationError> {
    match planned {
        PlannedAnswer::Complete(response) => ResponsesAnswer::Complete(response),
        PlannedAnswer::Stream => {
            let stream: Box<dyn SyncResponsesEventStream<Error = OperationError>> =
                Box::new(EmptySyncStream);
            ResponsesAnswer::Stream(stream)
        }
    }
}

pub(super) struct EmptySyncStream;

impl SyncResponsesEventStream for EmptySyncStream {
    type Error = OperationError;

    fn next_event(&mut self) -> Option<Result<UpstreamEvent, Self::Error>> {
        None
    }
}

pub(super) struct EmptyAsyncStream;

#[async_trait]
impl AsyncResponsesEventStream for EmptyAsyncStream {
    type Error = OperationError;

    async fn next_event(&mut self) -> Option<Result<UpstreamEvent, Self::Error>> {
        None
    }
}

impl ResponsesOperation for Operation {
    type Context = String;
    type Error = OperationError;

    fn responses(
        &self,
        request: &ResponsesRequest,
        context: Self::Context,
    ) -> Result<SyncResponsesAnswer<Self::Error>, Self::Error> {
        self.execute(false, request, context).map(sync_answer)
    }
}

#[async_trait]
impl AsyncResponsesOperation for Operation {
    type Context = String;
    type Error = OperationError;

    async fn aresponses(
        &self,
        request: &ResponsesRequest,
        context: Self::Context,
    ) -> Result<AsyncResponsesAnswer<Self::Error>, Self::Error> {
        let planned = self.execute(true, request, context)?;
        match planned {
            PlannedAnswer::Complete(response) => Ok(ResponsesAnswer::Complete(response)),
            PlannedAnswer::Stream => {
                let stream: Box<dyn AsyncResponsesEventStream<Error = Self::Error>> =
                    Box::new(EmptyAsyncStream);
                Ok(ResponsesAnswer::Stream(stream))
            }
        }
    }
}

pub(super) struct CallContextOperation;

impl CallContextOperation {
    #[must_use]
    pub(super) const fn new() -> Self {
        Self
    }
}

impl ResponsesOperation for CallContextOperation {
    type Context = CallContext<'static>;
    type Error = OperationError;

    fn responses(
        &self,
        _request: &ResponsesRequest,
        _context: Self::Context,
    ) -> Result<SyncResponsesAnswer<Self::Error>, Self::Error> {
        Ok(ResponsesAnswer::Complete(complete_response(RESPONSES_BODY)))
    }
}

#[async_trait]
impl AsyncResponsesOperation for CallContextOperation {
    type Context = CallContext<'static>;
    type Error = OperationError;

    async fn aresponses(
        &self,
        _request: &ResponsesRequest,
        _context: Self::Context,
    ) -> Result<AsyncResponsesAnswer<Self::Error>, Self::Error> {
        Ok(ResponsesAnswer::Complete(complete_response(RESPONSES_BODY)))
    }
}

pub(super) struct PinnedOperation {
    calls: Mutex<usize>,
}

impl PinnedOperation {
    #[must_use]
    pub(super) const fn new() -> Self {
        Self {
            calls: Mutex::new(0_usize),
        }
    }

    #[must_use]
    pub(super) fn calls(&self) -> usize {
        *self.calls.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn record(&self) {
        *self.calls.lock().unwrap_or_else(PoisonError::into_inner) += 1;
    }

    fn answer(&self) -> Result<SyncResponsesAnswer<OperationError>, OperationError> {
        self.record();
        Ok(ResponsesAnswer::Complete(complete_response(RESPONSES_BODY)))
    }
}

impl ResponsesOperation for PinnedOperation {
    type Context = CallState;
    type Error = OperationError;

    fn responses(
        &self,
        _request: &ResponsesRequest,
        _context: Self::Context,
    ) -> Result<SyncResponsesAnswer<Self::Error>, Self::Error> {
        self.answer()
    }
}

#[async_trait]
impl AsyncResponsesOperation for PinnedOperation {
    type Context = CallState;
    type Error = OperationError;

    async fn aresponses(
        &self,
        _request: &ResponsesRequest,
        _context: Self::Context,
    ) -> Result<AsyncResponsesAnswer<Self::Error>, Self::Error> {
        self.record();
        Ok(ResponsesAnswer::Complete(complete_response(RESPONSES_BODY)))
    }
}
