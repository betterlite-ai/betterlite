#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::SystemTime;

use async_trait::async_trait;
use betterlite_context::call_context::{CallContext, CallInputs};
use betterlite_models::controls::json_value::JsonValue;
use serde_json::value::RawValue;
use uuid::Uuid;

use crate::api::response_id_traversal::response_id::transcode;
use crate::api::responses_create::call::ResponsesCreateCall;
use crate::dispatch::Dispatch;
use crate::dispatch::NoRules;
use crate::dispatch::error::DispatchError;
use crate::dispatch::log::TracingCallLog;
use crate::operation::responses::{
    ResponsesCall, ResponsesFailure, ResponsesRequest, ResponsesResult,
};
use crate::operation::{CallResult, Operation};

struct AnsweredCall;

#[async_trait]
impl ResponsesCall for AnsweredCall {
    async fn create(
        &self,
        _call: &ResponsesCreateCall,
    ) -> Result<ResponsesResult, ResponsesFailure> {
        Ok(ResponsesResult::Raw(raw()))
    }
}

struct RefusingCall {
    not_built: Option<&'static str>,
}

#[async_trait]
impl ResponsesCall for RefusingCall {
    async fn create(
        &self,
        _call: &ResponsesCreateCall,
    ) -> Result<ResponsesResult, ResponsesFailure> {
        Err(ResponsesFailure {
            status: 429,
            error_type: Some(String::from("rate_limit_error")),
            param: None,
            code: Some(String::from("429")),
            message: String::from("slow down"),
            not_built: self.not_built,
        })
    }
}

fn raw() -> Box<RawValue> {
    RawValue::from_string(String::from("{\"id\":\"resp_1\"}")).unwrap()
}

fn create_call() -> ResponsesCreateCall {
    let fields = BTreeMap::from([
        (
            String::from("model"),
            JsonValue::Text(String::from("openai/gpt-4o")),
        ),
        (
            String::from("input"),
            JsonValue::Text(String::from("hello")),
        ),
    ]);
    transcode(&fields).unwrap()
}

async fn execute(calls: Arc<dyn ResponsesCall>) -> Result<CallResult, DispatchError> {
    let dispatch = Arc::new(Dispatch::new(
        Vec::new(),
        Arc::new(NoRules),
        Arc::new(TracingCallLog),
    ));
    let request = ResponsesRequest {
        call_id: String::from("call-1"),
        dispatch: Arc::clone(&dispatch),
        call: Box::new(create_call()),
        calls,
    };
    let context = CallContext::start(CallInputs {
        now: || SystemTime::UNIX_EPOCH,
        id: Uuid::nil,
        deadline: None,
        privacy: false,
    });
    dispatch
        .execute(Operation::Responses(request), &context)
        .await
}

#[tokio::test]
async fn the_port_answer_reaches_the_caller() {
    let result = execute(Arc::new(AnsweredCall)).await;
    let Ok(CallResult::Responses(ResponsesResult::Raw(value))) = result else {
        panic!("the entry should answer with the port's raw response");
    };
    assert_eq!(value.get(), "{\"id\":\"resp_1\"}");
}

#[tokio::test]
async fn a_port_failure_becomes_the_route_rejection() {
    let result = execute(Arc::new(RefusingCall { not_built: None })).await;
    let Err(DispatchError::Rejected {
        status,
        error_type,
        param,
        code,
        message,
    }) = result
    else {
        panic!("the port failure should reach the route as a rejection");
    };
    assert_eq!(status, 429);
    assert_eq!(error_type, "rate_limit_error");
    assert!(param.is_none());
    assert_eq!(code, "429");
    assert_eq!(message, "slow down");
}

#[tokio::test]
async fn an_interception_refusal_stays_not_built() {
    let result = execute(Arc::new(RefusingCall {
        not_built: Some("responses_mcp_gateway"),
    }))
    .await;
    let Err(DispatchError::NotBuilt { entry }) = result else {
        panic!("the interception refusal should stay not built");
    };
    assert_eq!(entry, "responses_mcp_gateway");
}
