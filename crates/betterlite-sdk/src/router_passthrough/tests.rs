#![cfg(test)]

mod support;

use std::collections::BTreeMap;
use std::error::Error as _;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::passthrough_call::{
    PassthroughBody, PassthroughCallError, PassthroughRouterCalls,
};
use betterlite_error::error::{ErrorClass, class_message};
use betterlite_logging::dynamic_callbacks::error::DynamicCallbackError;
use betterlite_logging::logging_privacy::CallbackMetadataError;
use betterlite_logging::logging_state::correlation::{CorrelationSettings, SecretRedaction};
use betterlite_models::decisions::Json;
use bytes::Bytes;
use indexmap::IndexMap;
use rstest::rstest;
use secrecy::ExposeSecret as _;
use serde_json::Number;

use self::support::{
    CallAnswer, ExecutorAnswer, MODEL_VALUE, PLAIN_ATTEMPT_VALUE, PROVIDER_VALUE, RecordingCall,
    RecordingExecutor, bad_request_class, cause_of, client_map, content_map, execute,
    executor_with, executor_with_runtime, fixed_now, full_args, full_map, generic_request,
    http_reply, json_text, message, minimal_args, minimal_map, number_of, pair, ports,
    proxy_client, rate_limited_class, recorded_logging, recording_executor,
    rejected_before_the_call, request_map, route_answer, router_with, runtime, runtime_with,
    success_handler, text, text_object, upstream_failure,
};
use super::args::read_args;
use super::executor::{PassthroughCall, PassthroughCallRequest, SdkPassthroughCall};
use super::logging::{HopError, hop_log};
use super::wire::passthrough_request;
use super::{
    ALLM_PASSTHROUGH_ROUTE, RouterPassthroughCalls, passthrough_executors, route_passthrough_call,
};
use crate::router_call_contract::error::{FailureCause, GenericError};
use crate::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};

#[tokio::test]
async fn executor_reads_the_named_arguments() {
    let call = execute(full_map()).await;
    let calls = call
        .calls
        .lock()
        .expect("the call log lock is not poisoned");
    let args = &calls
        .first()
        .expect("the executor calls the SDK route once")
        .args;
    assert_eq!(args.method, "POST");
    assert_eq!(args.endpoint, "v1/chat/completions");
    assert_eq!(args.model, MODEL_VALUE);
    assert_eq!(args.custom_llm_provider.as_deref(), Some(PROVIDER_VALUE));
    assert_eq!(args.api_base.as_deref(), Some("https://api.example.com"));
    assert_eq!(
        args.api_key
            .as_ref()
            .expect("the api key is read")
            .expose_secret(),
        "sk-test"
    );
    assert_eq!(
        args.request_query_params
            .as_ref()
            .and_then(|query| query.get("page"))
            .map(String::as_str),
        Some("2")
    );
    assert_eq!(args.request_headers, Some(vec![pair("x-request", "one")]));
    assert_eq!(args.params, Some(vec![pair("param", "one")]));
    assert_eq!(args.cookies, Some(vec![pair("session", "one")]));
    assert_eq!(args.content, None);
    assert!(args.files.is_none());
    assert!(args.client.is_none());
}

#[tokio::test]
async fn executor_reads_the_body_arguments() {
    let call = execute(full_map()).await;
    let calls = call
        .calls
        .lock()
        .expect("the call log lock is not poisoned");
    let args = &calls
        .first()
        .expect("the executor calls the SDK route once")
        .args;
    assert_eq!(
        args.data.as_ref().and_then(|data| data.get("field")),
        Some(&json_text("value"))
    );
    assert_eq!(
        args.json
            .as_ref()
            .and_then(|json| json.get("temperature"))
            .and_then(JsonValue::as_f64),
        Some(0.5)
    );
}

#[tokio::test]
async fn executor_leaves_absent_arguments_unset() {
    let call = execute(minimal_map()).await;
    let calls = call
        .calls
        .lock()
        .expect("the call log lock is not poisoned");
    let record = calls
        .first()
        .expect("the executor calls the SDK route once");
    let args = &record.args;
    assert_eq!(args.custom_llm_provider, None);
    assert_eq!(args.api_base, None);
    assert!(args.api_key.is_none());
    assert_eq!(args.request_query_params, None);
    assert_eq!(args.request_headers, None);
    assert_eq!(args.content, None);
    assert_eq!(args.data, None);
    assert!(args.files.is_none());
    assert_eq!(args.json, None);
    assert_eq!(args.params, None);
    assert_eq!(args.cookies, None);
    assert!(args.client.is_none());
    assert_eq!(
        args.extra.get("litellm_call_id"),
        Some(&json_text("generated-0"))
    );
    assert_eq!(args.extra.len(), 1);
}

#[tokio::test]
async fn executor_decodes_the_base64_content_and_uploads() {
    let call = execute(content_map()).await;
    let calls = call
        .calls
        .lock()
        .expect("the call log lock is not poisoned");
    let record = calls
        .first()
        .expect("the executor calls the SDK route once");
    assert_eq!(record.args.content, Some(Bytes::from_static(b"raw-bytes")));
    let files = record.args.files.as_ref().expect("the uploads are read");
    assert_eq!(files.len(), 2);
    let first = files.first().expect("the first upload is read");
    assert_eq!(first.field, "file");
    assert_eq!(first.filename, "a.txt");
    assert_eq!(first.content_type.as_deref(), Some("text/plain"));
    assert_eq!(first.bytes, Bytes::from_static(b"upload-a"));
    let second = files.get(1).expect("the second upload is read");
    assert_eq!(second.field, "file2");
    assert_eq!(second.filename, "b.bin");
    assert_eq!(second.content_type, None);
    assert_eq!(second.bytes, Bytes::from_static(b"upload-b"));
}

#[tokio::test]
async fn executor_reads_the_client_timeouts() {
    let call = execute(client_map()).await;
    let calls = call
        .calls
        .lock()
        .expect("the call log lock is not poisoned");
    let record = calls
        .first()
        .expect("the executor calls the SDK route once");
    let client = record.args.client.expect("the client timeouts are read");
    assert_eq!(client.timeout, Duration::from_secs(30));
    assert_eq!(
        client.connect_timeout,
        Duration::try_from_secs_f64(2.5).unwrap()
    );
}

#[tokio::test]
async fn executor_keeps_unknown_keys_in_extra() {
    let mut map = minimal_map();
    map.insert(String::from("aws_region_name"), text("us-east-1"));
    map.insert(String::from("model_id"), text("model-7"));
    map.insert(String::from("stream"), Json::Bool(true));
    map.insert(
        String::from("litellm_metadata"),
        text_object("user_id", "user-1"),
    );
    let call = execute(map).await;
    let calls = call
        .calls
        .lock()
        .expect("the call log lock is not poisoned");
    let extra = &calls
        .first()
        .expect("the executor calls the SDK route once")
        .args
        .extra;
    assert_eq!(extra.get("aws_region_name"), Some(&json_text("us-east-1")));
    assert_eq!(extra.get("model_id"), Some(&json_text("model-7")));
    assert_eq!(extra.get("stream"), Some(&JsonValue::Bool(true)));
    assert_eq!(
        extra
            .get("litellm_metadata")
            .and_then(JsonValue::as_object)
            .and_then(|fields| fields.get("user_id")),
        Some(&json_text("user-1"))
    );
    assert!(!extra.contains_key("method"));
    assert!(!extra.contains_key("endpoint"));
    assert!(!extra.contains_key("model"));
}

#[rstest]
#[case::required_text("method", Json::Number(Number::from(1_u8)), "method")]
#[case::null_model("model", Json::Null, "model")]
#[case::optional_text("api_key", Json::Bool(true), "api_key")]
#[case::query_params("request_query_params", Json::List(Vec::new()), "request_query_params")]
#[case::header_pair(
    "request_headers",
    Json::List(vec![Json::Text(String::from("one"))]),
    "request_headers"
)]
#[case::form_data("data", Json::Text(String::from("x")), "data")]
#[case::form_params("params", Json::Object(IndexMap::new()), "params")]
#[case::cookies("cookies", Json::Number(Number::from(1_u8)), "cookies")]
#[case::content_shape("content", Json::Text(String::from("x")), "content")]
#[case::content_payload("content", Json::Object(IndexMap::new()), "content")]
#[case::files_shape("files", Json::Object(IndexMap::new()), "files")]
#[case::upload_shape(
    "files",
    Json::List(vec![Json::Text(String::from("x"))]),
    "files"
)]
#[case::upload_filename(
    "files",
    Json::List(vec![Json::Object(IndexMap::from([(
        String::from("field"),
        Json::Text(String::from("file"))
    )]))]),
    "files"
)]
#[case::upload_unknown(
    "files",
    Json::List(vec![Json::Object(IndexMap::from([
        (String::from("field"), Json::Text(String::from("file"))),
        (String::from("filename"), Json::Text(String::from("a.txt"))),
        (
            String::from("data_base64"),
            Json::Text(String::from("dXBsb2FkLWE="))
        ),
        (String::from("size"), Json::Number(Number::from(1_u8)))
    ]))]),
    "size"
)]
#[case::client_shape("client", Json::List(Vec::new()), "client")]
#[case::client_timeout(
    "client",
    Json::Object(IndexMap::from([
        (
            String::from("timeout_seconds"),
            Json::Text(String::from("30"))
        ),
        (
            String::from("connect_timeout_seconds"),
            Json::Number(Number::from(1_u8))
        )
    ])),
    "client"
)]
#[case::client_negative(
    "client",
    Json::Object(IndexMap::from([
        (
            String::from("timeout_seconds"),
            Json::Number(Number::from(-1_i8))
        ),
        (
            String::from("connect_timeout_seconds"),
            Json::Number(Number::from(1_u8))
        )
    ])),
    "timeout_seconds"
)]
#[case::client_unknown(
    "client",
    Json::Object(IndexMap::from([
        (
            String::from("timeout_seconds"),
            Json::Number(Number::from(1_u8))
        ),
        (
            String::from("connect_timeout_seconds"),
            Json::Number(Number::from(1_u8))
        ),
        (
            String::from("retries"),
            Json::Number(Number::from(2_u8))
        )
    ])),
    "retries"
)]
#[case::content_base64(
    "content",
    Json::Object(IndexMap::from([(
        String::from("data_base64"),
        Json::Text(String::from("!!"))
    )])),
    "data_base64"
)]
#[case::content_unknown(
    "content",
    Json::Object(IndexMap::from([
        (
            String::from("data_base64"),
            Json::Text(String::from("cmF3"))
        ),
        (String::from("url"), Json::Text(String::from("https://x")))
    ])),
    "url"
)]
#[case::query_value(
    "request_query_params",
    Json::Object(IndexMap::from([(
        String::from("page"),
        Json::Number(Number::from(1_u8))
    )])),
    "request_query_params"
)]
#[case::pair_shape(
    "request_headers",
    Json::List(vec![Json::List(vec![Json::Text(String::from("one"))])]),
    "request_headers"
)]
#[case::session_id(
    "litellm_session_id",
    Json::Number(Number::from(1_u8)),
    "litellm_session_id"
)]
#[case::metadata_shape("litellm_metadata", Json::Text(String::from("x")), "litellm_metadata")]
#[tokio::test]
async fn executor_rejects_a_wrong_type(
    #[case] key: &str,
    #[case] value: Json,
    #[case] rejected: &str,
) {
    let mut map = minimal_map();
    map.insert(key.to_owned(), value);
    match rejected_before_the_call(map).await {
        FailureCause::Argument { key: named, .. } => assert_eq!(named, rejected),
        other => panic!("expected an argument error, got {other:?}"),
    }
}

#[tokio::test]
async fn executor_keeps_the_callback_error_typed() {
    let mut map = minimal_map();
    map.insert(String::from("internal_call_metadata"), Json::Bool(true));
    let FailureCause::Hop { error: hop, .. } = rejected_before_the_call(map).await else {
        panic!("the hop failure keeps its cause");
    };
    let HopError::Callback(DynamicCallbackError::Params(CallbackMetadataError::TrustedField {
        field,
    })) = hop.as_ref()
    else {
        panic!("the hop failure keeps the callback error");
    };
    assert_eq!(field.as_str(), "internal_call_metadata");
    assert!(hop.as_ref().source().is_some());
}

#[tokio::test]
async fn executor_keeps_the_json_error_typed() {
    let mut map = minimal_map();
    map.insert(String::from("metadata"), Json::Number(Number::from(1_u8)));
    let FailureCause::Hop { error: hop, .. } = rejected_before_the_call(map).await else {
        panic!("the hop failure keeps its cause");
    };
    let HopError::Json { source } = hop.as_ref() else {
        panic!("the hop failure keeps the json error");
    };
    assert!(source.is_data());
    let cause = hop
        .as_ref()
        .source()
        .expect("the hop error keeps its source");
    assert!(cause.downcast_ref::<serde_json::Error>().is_some());
}

#[tokio::test]
async fn executor_builds_the_hop_logging_state() {
    let call = execute(full_map()).await;
    let shared_log = recorded_logging(&call);
    let logging = shared_log.lock().await;
    let state = &logging.state;
    assert_eq!(state.model, MODEL_VALUE);
    assert_eq!(state.call_type, ALLM_PASSTHROUGH_ROUTE);
    assert_eq!(state.litellm_call_id, "call-1");
    assert_eq!(state.litellm_trace_id, "trace-1");
    assert_eq!(state.start_time, fixed_now());
    assert_eq!(state.message_copy_duration_ms, 0.0);
    assert_eq!(
        state
            .callback_dynamic_params
            .get("turn_off_message_logging"),
        None
    );
    assert_eq!(state.function_id, "fn-1");
    assert_eq!(state.stream, Some(true));
    assert_eq!(state.messages, Some(vec![message("default-message-value")]));
    assert_eq!(state.litellm_params.get("api_base"), Some(&text("")));
    let metadata = state
        .litellm_params
        .get("litellm_metadata")
        .expect("litellm_metadata is copied into litellm_params");
    assert_eq!(state.litellm_params.get("metadata"), Some(metadata));
    let Json::Object(fields) = metadata else {
        panic!("litellm_metadata stays an object in litellm_params");
    };
    assert_eq!(fields.get("user_id"), Some(&text("user-1")));
    assert_eq!(logging.correlation.trace_id, "");
    assert_eq!(logging.correlation.session_id, "");
}

#[tokio::test]
async fn executor_reads_the_per_request_redaction() {
    let mut map = minimal_map();
    map.insert(String::from("turn_off_message_logging"), Json::Bool(true));
    let call = execute(map).await;
    let shared_log = recorded_logging(&call);
    let logging = shared_log.lock().await;
    assert_eq!(
        logging
            .state
            .callback_dynamic_params
            .get("turn_off_message_logging"),
        Some(&Json::Bool(true))
    );
}

#[tokio::test]
async fn executor_reads_the_litellm_params_metadata() {
    let mut map = minimal_map();
    map.insert(
        String::from("litellm_params"),
        Json::Object(IndexMap::from([
            (String::from("timeout"), Json::Number(Number::from(30_u8))),
            (
                String::from("metadata"),
                Json::Object(IndexMap::from([(
                    String::from("turn_off_message_logging"),
                    Json::Bool(true),
                )])),
            ),
        ])),
    );
    let call = execute(map).await;
    {
        let shared_log = recorded_logging(&call);
        let logging = shared_log.lock().await;
        assert_eq!(
            logging
                .state
                .callback_dynamic_params
                .get("turn_off_message_logging"),
            Some(&Json::Bool(true))
        );
    }
    let calls = call
        .calls
        .lock()
        .expect("the call log lock is not poisoned");
    let args = &calls
        .first()
        .expect("the executor calls the SDK route once")
        .args;
    let params = args
        .extra
        .get("litellm_params")
        .and_then(JsonValue::as_object)
        .expect("the arguments keep the deployment parameters");
    assert_eq!(params.get("timeout").and_then(JsonValue::as_u64), Some(30));
}

#[tokio::test]
async fn executor_keeps_the_trusted_callback_vars() {
    let mut map = minimal_map();
    map.insert(
        String::from("litellm_trusted_callback_vars"),
        Json::Object(IndexMap::from([(
            String::from("newrelic_api_key"),
            text("trusted-key"),
        )])),
    );
    let call = execute(map).await;
    let shared_log = recorded_logging(&call);
    let logging = shared_log.lock().await;
    assert_eq!(
        logging
            .state
            .callback_dynamic_params
            .get("newrelic_api_key"),
        Some(&text("trusted-key"))
    );
    let trusted = &logging.state.trusted_callback_vars;
    assert_eq!(trusted.len(), 1);
    let (name, secret) = trusted.first().expect("the trusted variable is kept");
    assert_eq!(name.as_str(), "newrelic_api_key");
    assert_eq!(secret.expose_secret(), "trusted-key");
}

#[tokio::test]
async fn executor_honors_the_configured_correlation() {
    let mut map = minimal_map();
    map.insert(String::from("litellm_trace_id"), text("trace-1"));
    map.insert(String::from("litellm_session_id"), text("session-1"));
    let call = RecordingCall::replying(CallAnswer::Reply(http_reply(200, b"ok")));
    let executor = executor_with_runtime(
        Arc::clone(&call),
        None,
        runtime_with(CorrelationSettings {
            supports_correlation_logging: true,
            request_correlation_in_logs: true,
            secret_redaction: SecretRedaction::Enabled,
        }),
    );
    GenericCallExecutor::call(&executor, generic_request(map))
        .await
        .expect("the executor answers");
    let shared_log = recorded_logging(&call);
    let logging = shared_log.lock().await;
    assert_eq!(logging.correlation.trace_id, "trace-1");
    assert_eq!(logging.correlation.session_id, "session-1");
    assert_eq!(logging.state.litellm_session_id, "session-1");
}

#[tokio::test]
async fn executor_copies_the_explicit_metadata() {
    let mut map = minimal_map();
    map.insert(String::from("metadata"), text_object("team", "payments"));
    map.insert(
        String::from("litellm_metadata"),
        text_object("user_id", "user-1"),
    );
    let call = execute(map).await;
    let shared_log = recorded_logging(&call);
    let logging = shared_log.lock().await;
    let Json::Object(metadata) = logging
        .state
        .litellm_params
        .get("metadata")
        .expect("the explicit metadata is copied")
    else {
        panic!("metadata stays an object in litellm_params");
    };
    assert_eq!(metadata.get("team"), Some(&text("payments")));
}

#[tokio::test]
async fn executor_generates_a_call_id_when_none_is_given() {
    let call = execute(minimal_map()).await;
    let call_id = {
        let shared_log = recorded_logging(&call);
        let logging = shared_log.lock().await;
        let state = &logging.state;
        assert_eq!(state.litellm_call_id, "generated-0");
        assert_eq!(state.litellm_trace_id, "generated-1");
        assert_eq!(state.function_id, "");
        assert_eq!(state.stream, Some(false));
        state.litellm_call_id.clone()
    };
    let calls = call
        .calls
        .lock()
        .expect("the call log lock is not poisoned");
    let record = calls
        .first()
        .expect("the executor calls the SDK route once");
    assert_eq!(
        record.args.extra.get("litellm_call_id"),
        Some(&JsonValue::String(call_id))
    );
}

#[tokio::test]
async fn executor_holds_the_success_handler() {
    let handler = success_handler();
    let call = RecordingCall::replying(CallAnswer::Reply(http_reply(200, b"ok")));
    let executor = executor_with(Arc::clone(&call), Some(Arc::clone(&handler)));
    GenericCallExecutor::call(&executor, generic_request(minimal_map()))
        .await
        .expect("the executor answers");
    let shared_log = recorded_logging(&call);
    let logging = shared_log.lock().await;
    let held = logging
        .success
        .as_ref()
        .expect("the log holds the success handler");
    assert!(Arc::ptr_eq(held, &handler));
}

#[tokio::test]
async fn executor_returns_the_http_reply() {
    let call = RecordingCall::replying(CallAnswer::Reply(http_reply(201, b"created")));
    let executor = recording_executor(Arc::clone(&call));
    let answer = GenericCallExecutor::call(&executor, generic_request(minimal_map()))
        .await
        .expect("the executor relays the http reply");
    let GenericOutcome::Http(reply) = answer else {
        panic!("the passthrough executor answers with an http reply");
    };
    assert_eq!(reply.status, 201);
    assert_eq!(
        reply.headers,
        vec![(String::from("x-test"), String::from("yes"))]
    );
    let PassthroughBody::Full(body) = reply.body else {
        panic!("the fake route answers with a full body");
    };
    assert_eq!(&body[..], b"created");
}

#[tokio::test]
async fn executor_keeps_a_passthrough_call_error() {
    let call = RecordingCall::replying(CallAnswer::Failure(upstream_failure()));
    let executor = recording_executor(Arc::clone(&call));
    let Err(error) = GenericCallExecutor::call(&executor, generic_request(minimal_map())).await
    else {
        panic!("the upstream status is an error");
    };
    match cause_of(error) {
        FailureCause::Passthrough(PassthroughCallError::UpstreamStatus {
            status,
            headers,
            body,
        }) => {
            assert_eq!(status, 418);
            assert_eq!(
                headers,
                vec![(String::from("x-upstream"), String::from("teapot"))]
            );
            assert_eq!(&body[..], b"short and stout");
        }
        other => panic!("expected the upstream status unchanged, got {other:?}"),
    }
}

#[tokio::test]
async fn executor_calls_the_sdk_route() {
    let mut map = request_map(vec![
        ("method", Json::Text(String::from("POST"))),
        ("endpoint", Json::Text(String::from("v1/chat/completions"))),
        ("model", Json::Text(String::from("no-such-model"))),
    ]);
    let logging = Arc::new(tokio::sync::Mutex::new(
        hop_log(&mut map, None, &runtime()).expect("the hop log builds"),
    ));
    let args = read_args(map).expect("the arguments read");
    let http = proxy_client();
    let environment = BTreeMap::new();
    let passthrough_ports = ports();
    let request = PassthroughCallRequest {
        args,
        logging,
        http: &http,
        environment: &environment,
        ports: &passthrough_ports,
    };
    let Err(error) = SdkPassthroughCall.call(request).await else {
        panic!("an unknown model resolves no provider");
    };
    match error {
        PassthroughCallError::Resolution(_) => {}
        other => panic!("expected a resolution error, got {other:?}"),
    }
}

#[tokio::test]
async fn executor_names_return_one_executor() {
    let executors =
        passthrough_executors(proxy_client(), BTreeMap::new(), ports(), None, runtime());
    assert_eq!(executors.len(), 1);
    let (name, executor) = executors
        .first()
        .expect("the passthrough executor is registered");
    assert_eq!(name.as_str(), ALLM_PASSTHROUGH_ROUTE);
    let map = request_map(vec![
        ("method", Json::Text(String::from("POST"))),
        ("endpoint", Json::Text(String::from("v1/chat/completions"))),
        ("model", Json::Text(String::from("no-such-model"))),
    ]);
    let Err(error) = GenericCallExecutor::call(executor.as_ref(), generic_request(map)).await
    else {
        panic!("the registered executor is the passthrough executor");
    };
    match cause_of(error) {
        FailureCause::Passthrough(PassthroughCallError::Resolution(_)) => {}
        other => panic!("expected a resolution error, got {other:?}"),
    }
}

#[tokio::test]
async fn trait_sends_the_call_type_and_map() {
    let executor = RecordingExecutor::answering(ExecutorAnswer::Http(http_reply(200, b"ok")));
    let mut args = full_args();
    args.extra.insert(
        String::from("api_base"),
        JsonValue::String(String::from("https://deployment")),
    );
    let reply = route_answer(Arc::clone(&executor), None, args)
        .await
        .expect("the passthrough call answers");
    assert_eq!(reply.status, 200);
    let recorded = executor
        .calls
        .lock()
        .expect("the call log lock is not poisoned");
    let call = recorded
        .first()
        .expect("the engine calls the executor once");
    assert_eq!(call.call_type, ALLM_PASSTHROUGH_ROUTE);
    let args = &call.args;
    assert_eq!(args.get("method"), Some(&text("POST")));
    assert_eq!(args.get("endpoint"), Some(&text("v1/chat/completions")));
    assert_eq!(args.get("model"), Some(&text(MODEL_VALUE)));
    assert_eq!(args.get("api_base"), Some(&text("https://api.example.com")));
    assert_eq!(args.get("api_key"), Some(&text("sk-test")));
    assert_eq!(
        args.get("original_function"),
        Some(&text(PLAIN_ATTEMPT_VALUE))
    );
    assert_eq!(args.get("aws_region_name"), Some(&text("us-east-1")));
    assert_eq!(args.get("model_id"), Some(&text("model-7")));
}

#[tokio::test]
async fn trait_writes_the_content_and_uploads() {
    let executor = RecordingExecutor::answering(ExecutorAnswer::Http(http_reply(200, b"ok")));
    route_answer(Arc::clone(&executor), None, full_args())
        .await
        .expect("the passthrough call answers");
    let recorded = executor
        .calls
        .lock()
        .expect("the call log lock is not poisoned");
    let args = &recorded
        .first()
        .expect("the engine calls the executor once")
        .args;
    let content = args.get("content").expect("the content crosses the engine");
    let Json::Object(fields) = content else {
        panic!("the content crosses as an object");
    };
    assert_eq!(
        fields.get("data_base64"),
        Some(&text(&STANDARD.encode(b"raw-bytes")))
    );
    let files = args.get("files").expect("the uploads cross the engine");
    let Json::List(items) = files else {
        panic!("the uploads cross as a list");
    };
    let Json::Object(first) = items.first().expect("one upload crosses") else {
        panic!("an upload crosses as an object");
    };
    assert_eq!(first.get("field"), Some(&text("file")));
    assert_eq!(first.get("filename"), Some(&text("a.txt")));
    assert_eq!(first.get("content_type"), Some(&text("text/plain")));
    assert_eq!(
        first.get("data_base64"),
        Some(&text(&STANDARD.encode(b"upload-a")))
    );
}

#[tokio::test]
async fn trait_drops_the_provider_and_keeps_the_client() {
    let executor = RecordingExecutor::answering(ExecutorAnswer::Http(http_reply(200, b"ok")));
    route_answer(Arc::clone(&executor), None, full_args())
        .await
        .expect("the passthrough call answers");
    let recorded = executor
        .calls
        .lock()
        .expect("the call log lock is not poisoned");
    let call = recorded
        .first()
        .expect("the engine calls the executor once");
    assert!(!call.args.contains_key("custom_llm_provider"));
    assert!(!call.args.contains_key("passthrough_on_no_deployment"));
    let client = call
        .args
        .get("client")
        .expect("the client stays in the request map");
    let Json::Object(fields) = client else {
        panic!("the client crosses as an object");
    };
    let timeout = fields.get("timeout_seconds").expect("the timeout crosses");
    assert_eq!(number_of(timeout), 30.0);
    let connect = fields
        .get("connect_timeout_seconds")
        .expect("the connect timeout crosses");
    assert_eq!(number_of(connect), 2.5);
}

#[tokio::test]
async fn trait_returns_the_http_reply_as_it_is() {
    let executor = RecordingExecutor::answering(ExecutorAnswer::Http(http_reply(201, b"created")));
    let router = router_with(Arc::clone(&executor), None);
    let calls = RouterPassthroughCalls {
        generic: Arc::new(router),
    };
    let reply = calls
        .allm_passthrough_route(minimal_args())
        .await
        .expect("the passthrough call answers");
    assert_eq!(reply.status, 201);
    assert_eq!(
        reply.headers,
        vec![(String::from("x-test"), String::from("yes"))]
    );
    let PassthroughBody::Full(body) = reply.body else {
        panic!("the fake route answers with a full body");
    };
    assert_eq!(&body[..], b"created");
}

#[tokio::test]
async fn trait_keeps_a_passthrough_error() {
    let executor = RecordingExecutor::answering(ExecutorAnswer::Failure(GenericError::from(
        upstream_failure(),
    )));
    let router = router_with(Arc::clone(&executor), None);
    let calls = RouterPassthroughCalls {
        generic: Arc::new(router),
    };
    let Err(error) = calls.allm_passthrough_route(minimal_args()).await else {
        panic!("the upstream status is an error");
    };
    match error {
        PassthroughCallError::UpstreamStatus {
            status,
            headers,
            body,
        } => {
            assert_eq!(status, 418);
            assert_eq!(
                headers,
                vec![(String::from("x-upstream"), String::from("teapot"))]
            );
            assert_eq!(&body[..], b"short and stout");
        }
        other => panic!("expected the upstream status unchanged, got {other:?}"),
    }
}

#[rstest]
#[case::bad_request(bad_request_class("no deployment is available"), 400)]
#[case::rate_limited(rate_limited_class("the deployment is cooling down"), 429)]
#[tokio::test]
async fn trait_maps_a_router_failure_to_routing(#[case] class: ErrorClass, #[case] status: u16) {
    let message = class_message(&class);
    let executor = RecordingExecutor::answering(ExecutorAnswer::Http(http_reply(200, b"unused")));
    let router = router_with(Arc::clone(&executor), Some(GenericError::from(class)));
    let calls = RouterPassthroughCalls {
        generic: Arc::new(router),
    };
    let Err(error) = calls.allm_passthrough_route(minimal_args()).await else {
        panic!("the router failure is an error");
    };
    match error {
        PassthroughCallError::Routing {
            status: reported,
            message: reported_message,
        } => {
            assert_eq!(reported, status);
            assert_eq!(reported_message, message);
        }
        other => panic!("expected a routing error, got {other:?}"),
    }
}

#[tokio::test]
async fn trait_maps_an_unknown_call_type_to_routing() {
    let executor = RecordingExecutor::answering(ExecutorAnswer::Http(http_reply(200, b"unused")));
    let router = router_with(Arc::clone(&executor), None);
    let Err(error) = route_passthrough_call(
        &router,
        GenericRequest {
            call_type: String::from("video_generation"),
            args: minimal_map(),
        },
    )
    .await
    else {
        panic!("an unknown call type is an error");
    };
    match error {
        PassthroughCallError::Routing { status, message } => {
            assert_eq!(status, 500);
            assert!(message.contains("video_generation"), "{message}");
        }
        other => panic!("expected a routing error, got {other:?}"),
    }
}

#[tokio::test]
async fn trait_rejects_a_non_http_answer() {
    let executor = RecordingExecutor::answering(ExecutorAnswer::Json(Json::Null));
    let router = router_with(Arc::clone(&executor), None);
    let calls = RouterPassthroughCalls {
        generic: Arc::new(router),
    };
    let Err(error) = calls.allm_passthrough_route(minimal_args()).await else {
        panic!("a json answer is not a passthrough reply");
    };
    match error {
        PassthroughCallError::Routing { status, message } => {
            assert_eq!(status, 500);
            assert!(message.contains("not an http reply"), "{message}");
        }
        other => panic!("expected a routing error, got {other:?}"),
    }
}

#[test]
fn roundtrip_minimal_arguments_and_back() {
    let request = passthrough_request(minimal_args()).expect("the arguments write");
    assert_eq!(request.call_type, ALLM_PASSTHROUGH_ROUTE);
    let read = read_args(request.args).expect("the arguments read");
    let expected = minimal_args();
    assert_eq!(read.method, expected.method);
    assert_eq!(read.endpoint, expected.endpoint);
    assert_eq!(read.model, expected.model);
    assert_eq!(read.custom_llm_provider, expected.custom_llm_provider);
    assert_eq!(read.api_base, expected.api_base);
    assert_eq!(
        read.api_key.as_ref().map(|key| key.expose_secret()),
        expected.api_key.as_ref().map(|key| key.expose_secret())
    );
    assert_eq!(read.request_query_params, expected.request_query_params);
    assert_eq!(read.request_headers, expected.request_headers);
    assert_eq!(read.content, expected.content);
    assert_eq!(read.data, expected.data);
    assert!(read.files.is_none());
    assert_eq!(read.json, expected.json);
    assert_eq!(read.params, expected.params);
    assert_eq!(read.cookies, expected.cookies);
    assert!(read.client.is_none());
    assert_eq!(read.extra, expected.extra);
}

#[test]
fn roundtrip_every_argument_and_back() {
    let request = passthrough_request(full_args()).expect("the arguments write");
    let read = read_args(request.args).expect("the arguments read");
    let expected = full_args();
    assert_eq!(read.method, expected.method);
    assert_eq!(read.endpoint, expected.endpoint);
    assert_eq!(read.model, expected.model);
    assert_eq!(read.custom_llm_provider, expected.custom_llm_provider);
    assert_eq!(read.api_base, expected.api_base);
    assert_eq!(
        read.api_key.as_ref().map(|key| key.expose_secret()),
        expected.api_key.as_ref().map(|key| key.expose_secret())
    );
    assert_eq!(read.request_query_params, expected.request_query_params);
    assert_eq!(read.request_headers, expected.request_headers);
    assert_eq!(read.content, expected.content);
    assert_eq!(read.data, expected.data);
    assert_eq!(read.json, expected.json);
    assert_eq!(read.params, expected.params);
    assert_eq!(read.cookies, expected.cookies);
    let client = read.client.expect("the client is read back");
    let expected_client = expected.client.expect("the expected client is set");
    assert_eq!(client.timeout, expected_client.timeout);
    assert_eq!(client.connect_timeout, expected_client.connect_timeout);
    let files = read.files.expect("the uploads are read back");
    let expected_files = expected.files.expect("the expected uploads are set");
    assert_eq!(files.len(), expected_files.len());
    let upload = files.first().expect("the upload is read back");
    let expected_upload = expected_files.first().expect("the expected upload is set");
    assert_eq!(upload.field, expected_upload.field);
    assert_eq!(upload.filename, expected_upload.filename);
    assert_eq!(upload.content_type, expected_upload.content_type);
    assert_eq!(upload.bytes, expected_upload.bytes);
    assert_eq!(read.extra, expected.extra);
}
