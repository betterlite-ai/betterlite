use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_http::interactions::base::Params;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_openai::api::responses_event_records::records::ResponsesAPIStreamingResponse as UpstreamEvent;
use betterlite_openai::api::responses_objects::ResponsesApiResponse;
use serde_json::Number;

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
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub(super) enum OperationError {
    #[error("{0}")]
    Refused(String),
}

#[derive(Debug, PartialEq)]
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
            passthrough: request.passthrough.clone(),
        }
    }
}

#[derive(Debug, PartialEq)]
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

struct AnswerMap<T> {
    complete: fn(Box<ResponsesApiResponse>) -> T,
    stream: fn() -> T,
}

impl Operation {
    #[must_use]
    pub(super) fn new() -> Self {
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
        }
    }

    fn answer<T>(
        &self,
        asynchronous: bool,
        request: &ResponsesRequest,
        context: String,
        map: AnswerMap<T>,
    ) -> Result<T, OperationError> {
        match self.execute(asynchronous, request, context)? {
            PlannedAnswer::Complete(response) => Ok((map.complete)(response)),
            PlannedAnswer::Stream => Ok((map.stream)()),
        }
    }
}

fn complete_response(body: &str) -> Box<ResponsesApiResponse> {
    Box::new(serde_json::from_str(body).expect("the responses fixture parses"))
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
        self.answer(
            false,
            request,
            context,
            AnswerMap {
                complete: ResponsesAnswer::Complete,
                stream: || {
                    let stream: Box<dyn SyncResponsesEventStream<Error = Self::Error>> =
                        Box::new(EmptySyncStream);
                    ResponsesAnswer::Stream(stream)
                },
            },
        )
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
        self.answer(
            true,
            request,
            context,
            AnswerMap {
                complete: ResponsesAnswer::Complete,
                stream: || {
                    let stream: Box<dyn AsyncResponsesEventStream<Error = Self::Error>> =
                        Box::new(EmptyAsyncStream);
                    ResponsesAnswer::Stream(stream)
                },
            },
        )
    }
}
