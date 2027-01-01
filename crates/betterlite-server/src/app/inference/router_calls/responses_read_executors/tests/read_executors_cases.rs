use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::response_id_codecs::response::{
    build_response_id, get_model_id_from_response_id,
};
use betterlite_error::error::ErrorClass;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{serve, serve_each};
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_models::decisions::Json;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_sdk::call_wrapper::ports::{IdSource as _, WrapperClock as _};
use betterlite_sdk::router_call_contract::GenericOutcome;
use betterlite_sdk::router_call_contract::error::{FailureCause, GenericError};
use betterlite_sdk::router_container::stack::init;
use betterlite_server_ops::policy_catalog_routes::sdk::ports::Runtime as SdkRuntime;
use indexmap::IndexMap;
use rstest::rstest;

use super::{JSON_HEADERS, installed, json_request};
use crate::app::inference::attempt_metadata::tests::logging;
use crate::app::inference::router_calls::responses_read_executors::handoff::carry_call_details;
use crate::app::inference::router_calls::responses_read_executors::route::route_request;
use crate::app::inference::router_calls::router_calls;
use crate::messages_call::outcome::MessagesOutcome;
use crate::routes::tests::state_in;
use crate::state::ServerState;

const GET_BODY: &str = r#"{"id":"resp_read","model":"read-model","object":"response","created_at":1,"status":"completed","output":[]}"#;
const CANCEL_BODY: &str = r#"{"id":"resp_read","model":"read-model","object":"response","created_at":2,"status":"cancelled","output":[]}"#;
const DELETE_BODY: &str = r#"{"id":"resp_read","object":"response","deleted":true}"#;
const ITEMS_BODY: &str = r#"{"object":"list","data":[{"id":"item_1"}],"has_more":false}"#;
const RATE_HEADERS: [(&str, &str); 2] = [
    ("content-type", "application/json"),
    ("x-ratelimit-remaining-requests", "7"),
];
const REJECTED: &str = r#"{"error":{"message":"Invalid input","type":"invalid_request_error","param":"input","code":"invalid_input"}}"#;
const LIMITED: &str = r#"{"error":{"message":"Rate limit reached for requests","type":"requests","code":"rate_limit_exceeded"}}"#;
const READ_ARGS: &str =
    r#"{"model":"read-group","response_id":"resp_read","litellm_call_id":"read-call"}"#;
const DIRECT_ARGS: &str = r#"{"model":"openai/read-model","api_key":"caller-key","response_id":"resp_read","litellm_call_id":"read-call"}"#;
const NEUTRAL_FAILURE: &str = r#"{"error":{"message":"upstream broke"}}"#;
const MODERATION_ARGS: &str =
    r#"{"model":"guard","input":"hello","litellm_call_id":"moderation-call"}"#;

// one read group and one moderation group, both at the fixture upstream
fn read_config(address: SocketAddr) -> String {
    format!(
        "model_list:\n  - model_name: read-group\n    model_info:\n      id: read-one\n    litellm_params:\n      model: openai/read-model\n      api_base: http://{address}/v1\n      api_key: deployment-key\n  - model_name: guard\n    model_info:\n      id: guard-one\n    litellm_params:\n      model: openai/omni-moderation-latest\n      api_base: http://{address}/v1\n      api_key: deployment-key\nrouter_settings:\n  num_retries: 0\n"
    )
}

// only GET re-encodes the returned id, with the routed litellm_metadata.model_info.id
#[rstest]
#[case::get("aget_responses", "GET /v1/responses/resp_read", GET_BODY, true)]
#[case::delete(
    "adelete_responses",
    "DELETE /v1/responses/resp_read",
    DELETE_BODY,
    false
)]
#[case::cancel(
    "acancel_responses",
    "POST /v1/responses/resp_read/cancel",
    CANCEL_BODY,
    false
)]
#[case::input_items(
    "alist_input_items",
    "GET /v1/responses/resp_read/input_items",
    ITEMS_BODY,
    false
)]
#[tokio::test]
async fn read_executors_answer_from_the_routed_deployment(
    #[case] name: &str,
    #[case] line: &str,
    #[case] body: &str,
    #[case] encoded: bool,
) {
    let upstream = serve(reply("200 fixture", &JSON_HEADERS, body), Duration::ZERO).unwrap();
    let address = upstream.address;
    let state = installed(&read_config(address));
    let calls = router_calls(&state).unwrap();
    let outcome = Box::pin(calls.call_types.call(name, json_request(READ_ARGS)))
        .await
        .unwrap();
    let GenericOutcome::Json(Json::Object(fields)) = outcome else {
        panic!("{name} answered no JSON object");
    };
    let Some(Json::Object(hidden)) = fields.get("_hidden_params") else {
        panic!("{name} answered no hidden params: {fields:?}");
    };
    assert_eq!(
        hidden.get("model_id"),
        Some(&Json::Text(String::from("read-one")))
    );
    assert_eq!(
        hidden.get("api_base"),
        Some(&Json::Text(format!("http://{address}/v1")))
    );
    let Json::Object(expected) = serde_json::from_str::<Json>(body).unwrap() else {
        panic!("the fixture body is an object");
    };
    assert_eq!(fields.get("object"), expected.get("object"));
    if encoded {
        let Some(Json::Text(id)) = fields.get("id") else {
            panic!("{name} answered no id: {fields:?}");
        };
        assert_eq!(
            get_model_id_from_response_id(Some(id)).as_deref(),
            Some("read-one")
        );
    } else {
        assert_eq!(fields.get("id"), expected.get("id"));
    }
    let sent = upstream.finish().unwrap();
    assert!(sent.line.starts_with(line), "{}", sent.line);
    assert!(sent.head.contains("deployment-key"), "{}", sent.head);
}

// each name the executors register is one the router's call type table finds
#[rstest]
#[case::get("aget_responses")]
#[case::delete("adelete_responses")]
#[case::cancel("acancel_responses")]
#[case::input_items("alist_input_items")]
#[case::moderation("moderation")]
fn read_executors_register_the_five_call_types(#[case] name: &str) {
    let unused: SocketAddr = "127.0.0.1:9".parse().unwrap();
    let state = installed(&read_config(unused));
    let calls = router_calls(&state).unwrap();
    calls.call_types.executors.executor(name).unwrap();
}

// router.amoderation runs litellm.amoderation once, whose provider failure carries the body's type and param
#[tokio::test]
async fn read_executors_moderation_failure_keeps_the_provider_fields() {
    let upstream = serve(
        reply("400 fixture", &RATE_HEADERS, REJECTED),
        Duration::ZERO,
    )
    .unwrap();
    let state = installed(&read_config(upstream.address));
    let calls = router_calls(&state).unwrap();
    let answer = Box::pin(
        calls
            .call_types
            .call("moderation", json_request(MODERATION_ARGS)),
    )
    .await;
    let Err(GenericError::Failed(failure)) = answer else {
        panic!("the moderation call did not fail");
    };
    let FailureCause::Class(ErrorClass::Api(details)) = &failure.cause else {
        panic!("the failure is no APIError: {:?}", failure.cause);
    };
    assert_eq!(details.status, 400);
    assert_eq!(
        details.context.body_type.as_deref(),
        Some("invalid_request_error")
    );
    assert_eq!(details.context.body_param.as_deref(), Some("input"));
    let headers = failure.response_headers.as_ref().expect("provider headers");
    assert_eq!(headers.get("x-ratelimit-remaining-requests"), Some("7"));
    let sent = upstream.finish().unwrap();
    assert_eq!(sent.line, "POST /v1/moderations HTTP/1.1");
    assert!(
        sent.body.contains(r#""model":"omni-moderation-latest""#),
        "{}",
        sent.body
    );
}

// a 429 on GET is litellm.RateLimitError with the provider's headers, not a bare APIError
#[tokio::test]
async fn read_executors_read_failure_keeps_the_exception_class() {
    let upstream = serve(reply("429 fixture", &RATE_HEADERS, LIMITED), Duration::ZERO).unwrap();
    let state = installed(&read_config(upstream.address));
    let calls = router_calls(&state).unwrap();
    let answer = Box::pin(
        calls
            .call_types
            .call("aget_responses", json_request(READ_ARGS)),
    )
    .await;
    let Err(GenericError::Failed(failure)) = answer else {
        panic!("the read did not fail");
    };
    let FailureCause::Class(ErrorClass::RateLimit(_)) = &failure.cause else {
        panic!("the failure is no RateLimitError: {:?}", failure.cause);
    };
    let headers = failure.response_headers.as_ref().expect("provider headers");
    assert_eq!(headers.get("x-ratelimit-remaining-requests"), Some("7"));
    upstream.finish().unwrap();
}

// RateLimitErrorRetries names the class, so a rate-limited read retries where num_retries is 0
#[tokio::test]
async fn read_executors_retry_policy_reads_the_read_failure_class() {
    let upstream = serve_each(vec![
        reply("429 fixture", &RATE_HEADERS, LIMITED),
        reply("200 fixture", &JSON_HEADERS, GET_BODY),
    ])
    .unwrap();
    let config = read_config(upstream.address).replace(
        "num_retries: 0\n",
        "num_retries: 0\n  retry_policy:\n    RateLimitErrorRetries: 1\n",
    );
    let state = installed(&config);
    let calls = router_calls(&state).unwrap();
    Box::pin(
        calls
            .call_types
            .call("aget_responses", json_request(READ_ARGS)),
    )
    .await
    .unwrap();
    let sent = upstream.finish().unwrap();
    assert_eq!(sent.len(), 2, "the rate-limited read ran again");
}

// aget_responses maps a failure with the provider the id names: OpenRouter answers a 500 as APIError, OpenAI as InternalServerError
#[tokio::test]
async fn read_executors_read_failure_takes_the_provider_the_id_names() {
    let upstream = serve(
        reply("500 fixture", &JSON_HEADERS, NEUTRAL_FAILURE),
        Duration::ZERO,
    )
    .unwrap();
    let state = installed(&read_config(upstream.address));
    let calls = router_calls(&state).unwrap();
    let encoded = build_response_id(Some("openrouter"), Some("read-one"), "resp_read");
    let args = format!(r#"{{"response_id":"{encoded}","litellm_call_id":"read-call"}}"#);
    let answer = Box::pin(calls.call_types.call("aget_responses", json_request(&args))).await;
    let Err(GenericError::Failed(failure)) = answer else {
        panic!("the read did not fail");
    };
    let FailureCause::Class(ErrorClass::Api(details)) = &failure.cause else {
        panic!("the failure is no APIError: {:?}", failure.cause);
    };
    assert_eq!(details.status, 500);
    let sent = upstream.finish().unwrap();
    assert!(
        sent.line.starts_with("GET /v1/responses/resp_read"),
        "{}",
        sent.line
    );
}

// the proxy's litellm_logging_obj, under a call id the arguments don't carry
fn supplied_logging(call_id: &str) -> LoggingState {
    let runtime = SdkRuntime {
        start: Instant::now(),
    };
    let logged = init("aget_responses", Some(call_id), &runtime, &runtime);
    let mut correlation = CorrelationContext::default();
    let setup = CorrelationSetup {
        context: &mut correlation,
        settings: CorrelationSettings::default(),
    };
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap();
    LoggingState::new(
        logged,
        setup,
        &redactor,
        || runtime.next_call_id(),
        || runtime.monotonic(),
    )
    .unwrap()
}

// route_request's GET on the proxy's logging object, whose pre_call log the provider call writes; the call id _hidden_params names
async fn stamped_call_id(state: &Arc<ServerState>, args: &str) -> Option<String> {
    let logging = Arc::new(Mutex::new(supplied_logging("supplied-call")));
    let data = serde_json::from_str(args).unwrap();
    let outcome = Box::pin(route_request(
        state,
        "aget_responses",
        data,
        true,
        Some(&logging),
    ))
    .await
    .unwrap();
    let logged = logging.lock().unwrap();
    assert!(
        logged.model_call_details.contains_key("additional_args"),
        "the provider call logged on another object"
    );
    drop(logged);
    let MessagesOutcome::Message { hidden, .. } = outcome else {
        panic!("the read answered a stream");
    };
    hidden
        .get("litellm_call_id")
        .and_then(JsonValue::as_str)
        .map(str::to_owned)
}

// with no router installed, a caller api_key sends route_request to the executor on the caller's logging object, so the stamped call id is its own
#[tokio::test]
async fn read_executors_direct_read_stamps_the_supplied_logging() {
    let upstream = serve(
        reply("200 fixture", &JSON_HEADERS, GET_BODY),
        Duration::ZERO,
    )
    .unwrap();
    let lookup = BTreeMap::from([
        (
            String::from("OPENAI_BASE_URL"),
            format!("http://{}/v1", upstream.address),
        ),
        (String::from("OPENAI_API_KEY"), String::from("env-key")),
    ]);
    let config = ConfigLoader {
        lookup: lookup.clone(),
    }
    .load("model_list: []\n")
    .unwrap();
    let state = state_in(&config, lookup);
    assert_eq!(
        Box::pin(stamped_call_id(&state, DIRECT_ARGS))
            .await
            .as_deref(),
        Some("supplied-call")
    );
    let sent = upstream.finish().unwrap();
    assert!(
        sent.line.starts_with("GET /v1/responses/resp_read"),
        "{}",
        sent.line
    );
}

// with a router installed, the by-id read runs the router's call with fallbacks on the caller's logging object, not on one built from litellm_call_id
#[tokio::test]
async fn read_executors_routed_read_stamps_the_supplied_logging() {
    let upstream = serve(
        reply("200 fixture", &JSON_HEADERS, GET_BODY),
        Duration::ZERO,
    )
    .unwrap();
    let state = installed(&read_config(upstream.address));
    assert_eq!(
        Box::pin(stamped_call_id(&state, READ_ARGS))
            .await
            .as_deref(),
        Some("supplied-call")
    );
    let sent = upstream.finish().unwrap();
    assert!(
        sent.line.starts_with("GET /v1/responses/resp_read"),
        "{}",
        sent.line
    );
    assert!(sent.head.contains("deployment-key"), "{}", sent.head);
}

fn attempt_details(args: &str, started: &str) -> LoggingState {
    let mut attempt = supplied_logging("attempt");
    attempt.model_call_details.extend([
        (String::from("additional_args"), Json::Text(args.to_owned())),
        (
            String::from("first_api_call_start_time"),
            Json::Text(started.to_owned()),
        ),
    ]);
    attempt
}

// llm_http_handler's pre_call rewrites additional_args on every attempt and sets the first start time once
#[test]
fn read_executors_call_details_reach_the_request_object_and_keep_the_first_start() {
    let handle = logging(0.0);
    let mut first = attempt_details("one", "t1");
    carry_call_details(&handle, &mut first);
    let mut second = attempt_details("two", "t2");
    carry_call_details(&handle, &mut second);
    let held = handle.state.lock().unwrap();
    assert_eq!(
        held.model_call_details.get("additional_args"),
        Some(&Json::Text(String::from("two")))
    );
    assert_eq!(
        held.model_call_details.get("first_api_call_start_time"),
        Some(&Json::Text(String::from("t1")))
    );
    assert!(second.model_call_details.is_empty());
}

// _pre_call writes the masked base onto both litellm_params copies, and an attempt that never reached it leaves the request's base
#[rstest]
#[case::reached(true, "http://provider/v1")]
#[case::not_reached(false, "kept")]
fn read_executors_the_attempt_base_reaches_both_litellm_params_copies(
    #[case] reached: bool,
    #[case] expected: &str,
) {
    let handle = logging(0.0);
    let kept = Json::Text(String::from("kept"));
    {
        let mut prepared = handle.state.lock().unwrap();
        prepared
            .litellm_params
            .insert(String::from("api_base"), kept.clone());
        let copy = IndexMap::from([(String::from("api_base"), kept)]);
        prepared
            .model_call_details
            .insert(String::from("litellm_params"), Json::Object(copy));
    }
    let mut attempt = supplied_logging("attempt");
    let base = Json::Text(String::from("http://provider/v1"));
    attempt
        .litellm_params
        .insert(String::from("api_base"), base);
    if reached {
        let sent = Json::Text(String::from("sent"));
        attempt
            .model_call_details
            .insert(String::from("additional_args"), sent);
    }
    carry_call_details(&handle, &mut attempt);
    let request = handle.state.lock().unwrap();
    let wanted = Json::Text(expected.to_owned());
    assert_eq!(request.litellm_params.get("api_base"), Some(&wanted));
    let Some(Json::Object(copy)) = request.model_call_details.get("litellm_params") else {
        panic!("the request's details lost their litellm_params");
    };
    assert_eq!(copy.get("api_base"), Some(&wanted));
}
