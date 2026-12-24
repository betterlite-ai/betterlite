use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::http::{HeaderMap, HeaderValue};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_logging::passthrough_stream_logging::object::{
    StreamLoggingObject, StreamSuccessCall, StreamSuccessDispatch,
};
use betterlite_logging::passthrough_stream_logging::types::EndpointType;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use indexmap::IndexMap;
use rstest::rstest;
use serde_json::json;

use super::super::logging::HooksAdapter;
use crate::guardrails::callback_caps::errors::{HttpException, ProxyHookError};
use crate::pass_through_lifecycle::request_prep::errors::PassThroughError;
use crate::pass_through_lifecycle::request_prep::logging::PassThroughLoggingObject;
use crate::pass_through_lifecycle::request_prep::types::{
    FailureCause, PreCallInput, ProxyHooks as _, ResponseView,
};
use crate::proxy_logging::testing::{TestProxyLogging, proxy_logging};

struct NoopDispatch;

#[async_trait]
impl StreamSuccessDispatch for NoopDispatch {
    async fn dispatch_success(&self, _call: StreamSuccessCall<'_>) {}
}

fn harness() -> (TestProxyLogging, HooksAdapter) {
    let test_logging = proxy_logging().unwrap();
    let adapter = HooksAdapter {
        logging: Arc::clone(&test_logging.logging),
    };
    (test_logging, adapter)
}

fn key() -> UserAPIKeyAuth {
    UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap()
}

fn body() -> JsonMap {
    serde_json::from_value(json!({"model": "gpt-4o", "messages": []})).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn logging_pre_call_hands_back_the_hooked_body() {
    let (test_logging, adapter) = harness();
    let logging_obj = Arc::new(PassThroughLoggingObject {
        object: Arc::new(StreamLoggingObject {
            slot: Mutex::new(None),
            dispatch: Arc::new(NoopDispatch),
        }),
        passthrough_guardrails_config: Mutex::new(None),
    });
    let auth = key();
    let data = body();

    let hooked = adapter.pre_call_hook(PreCallInput {
        auth: &auth,
        body: &data,
        logging_obj: &logging_obj,
        call_type: "pass_through_endpoint",
        endpoint_type: EndpointType::Generic,
    });

    assert_eq!(hooked.unwrap(), data);
    assert_eq!(test_logging.hooks.calls().pre_calls, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn logging_response_headers_come_back_from_the_hooks() {
    let (test_logging, adapter) = harness();
    test_logging.hooks.set_headers(BTreeMap::from([(
        "x-callback".to_owned(),
        "added".to_owned(),
    )]));
    let mut request_headers = HeaderMap::new();
    request_headers.insert("x-request", HeaderValue::from_static("1"));
    let response = ResponseView {
        status: 200,
        headers: HeaderMap::new(),
    };

    let added = adapter.post_call_headers_hook(&body(), &key(), &response, &request_headers);

    assert_eq!(
        added.unwrap(),
        Some(IndexMap::from([(
            "x-callback".to_owned(),
            "added".to_owned()
        )]))
    );
    assert_eq!(test_logging.hooks.calls().headers, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn logging_success_hook_answer_replaces_the_response() {
    let (test_logging, adapter) = harness();
    test_logging
        .hooks
        .set_success(Ok(json!({"id": "replaced", "usage": {"total_tokens": 3}})));
    let response: Json = serde_json::from_value(json!({"id": "upstream"})).unwrap();

    let answered = adapter.post_call_success_hook(body(), &key(), response);

    let expected: Json =
        serde_json::from_value(json!({"id": "replaced", "usage": {"total_tokens": 3}})).unwrap();
    assert_eq!(answered.unwrap(), expected);
    assert_eq!(test_logging.hooks.calls().successes, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn logging_success_hook_error_is_the_raised_hook_error() {
    let (test_logging, adapter) = harness();
    let raised = ProxyHookError::Http {
        status: 400,
        detail: "blocked by a guardrail".to_owned(),
    };
    test_logging.hooks.set_success(Err(raised.clone()));
    let response: Json = serde_json::from_value(json!({"id": "upstream"})).unwrap();

    let answered = adapter.post_call_success_hook(body(), &key(), response);

    let Err(PassThroughError::HookRaised { source }) = answered else {
        panic!("the hook error comes back as HookRaised");
    };
    assert_eq!(source, raised);
}

#[rstest]
#[case::other(FailureCause::Other("upstream failed".to_owned()))]
#[case::http(FailureCause::Http(HttpException {
    status: 502,
    detail: "bad gateway".to_owned(),
}))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn logging_failure_hook_reaches_the_hooks_and_drops_their_answer(
    #[case] cause: FailureCause,
) {
    let (test_logging, adapter) = harness();
    test_logging.hooks.set_failure(Some(HttpException {
        status: 418,
        detail: "replaced".to_owned(),
    }));

    let reported =
        adapter.post_call_failure_hook(&key(), &cause, body(), Some("Traceback".to_owned()));

    reported.unwrap();
    assert_eq!(test_logging.hooks.calls().failures, 1);
}
