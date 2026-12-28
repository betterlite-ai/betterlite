#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use axum::http::{HeaderMap, Request};
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::mode::LitellmParamsMode;
use betterlite_config::sections::settings::JsonValue;
use betterlite_http::error::HttpError;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::ChatRequest;
use betterlite_tokenizer::count::Counter;
use betterlite_tokenizer::count::runtime::runtime_counter;
use futures_util::StreamExt as _;
use futures_util::stream::{self, BoxStream};
use rstest::rstest;

use super::super::logging::ChatParking;
use super::super::tests::{DONE, FIRST, LAST, booted, caller as api_key, config};
use super::super::{ChatStreamInput, StreamCaller, chat_stream, logged_request};
use super::chat_parking;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::callback_caps::traits::ProxyCallback;
use crate::guardrails::proxy_stream_wrapper::error::StreamWrapError;
use crate::guardrails::proxy_stream_wrapper::serve_log::{
    ParkedStreamLogging, discard_for_failure,
};
use crate::proxy_logging::deferred_stream::tests::support::{
    FakeBases, Hooked, Listed, hook_execution, installed_parts, lock, stream_state,
};
use crate::proxy_logging::state::callbacks::add_guardrail_callbacks;
use crate::proxy_logging::stream_guardrails::install_stream_parts;
use crate::routes::chat::call_hooks::tests::drain_tasks;
use crate::state::ServerState;

const GUARD: &str = "parkingGuard";
const GPT_4O_REPLY: &str = r#"{"object":"chat.completion","model":"gpt-4o","usage":{"prompt_tokens":1000,"completion_tokens":500,"total_tokens":1500}}"#;

fn post_call() -> LitellmParamsMode {
    LitellmParamsMode::One("post_call".to_owned())
}

fn blocked() -> ProxyHookError {
    ProxyHookError::Http {
        status: 400,
        detail: "the guardrail blocked the stream".to_owned(),
    }
}

// a booted server whose ProxyLogging lists one guardrail, with stream parts whose bases answer it when installed
async fn guarded(
    event_hook: Option<LitellmParamsMode>,
    parts: bool,
    answer: Result<Option<JsonValue>, ProxyHookError>,
) -> (Arc<ServerState>, Arc<Hooked>) {
    let (_router, server) = Box::pin(booted(&config("127.0.0.1:9", ""))).await;
    let logging = &server.shared.proxy_logging;
    if parts {
        let bases = FakeBases(BTreeMap::from([(GUARD, event_hook)]));
        install_stream_parts(logging, installed_parts(&hook_execution(bases))).unwrap();
    }
    let hooked = Arc::new(Hooked::named(GUARD, answer));
    let listed: Arc<dyn ProxyCallback> = Arc::<Hooked>::clone(&hooked);
    add_guardrail_callbacks(logging, Arc::new(Listed(vec![listed])));
    (server, hooked)
}

fn counter(server: &ServerState) -> Arc<Counter> {
    let client = Arc::new(server.shared.client.clone());
    let built = runtime_counter(
        &server.config,
        &client,
        &server.shared.model_cost.load().catalog,
    )
    .unwrap();
    Arc::new(built)
}

fn caller_over(server: &Arc<ServerState>, state: &Arc<Mutex<LoggingState>>) -> StreamCaller {
    let (parts, ()) = Request::new(()).into_parts();
    let data: JsonObject = serde_json::from_str(r#"{"model":"chat","stream":true}"#).unwrap();
    StreamCaller {
        server: Arc::clone(server),
        source_key: None,
        data,
        parts,
        logging: Some(Arc::clone(state)),
        cache: None,
        failure: None,
    }
}

fn request_state() -> Arc<Mutex<LoggingState>> {
    Arc::new(Mutex::new(stream_state()))
}

#[tokio::test]
async fn parking_arms_one_parking_that_the_logged_request_holds() {
    let (server, _hooked) = guarded(Some(post_call()), true, Ok(None)).await;
    let state = request_state();
    let caller = caller_over(&server, &state);
    let tokens = Arc::clone(&server.chat_calls().unwrap().counter);
    let parking = chat_parking(&caller, &tokens, &api_key())
        .await
        .unwrap()
        .expect("a post_call guardrail arms the stream");
    assert!(Arc::ptr_eq(&parking.state, &state));
    assert!(lock(&state).parked.on_complete.is_some());
    assert_eq!(
        lock(&parking.request_data.0).get("model"),
        Some(&GuardrailValue::Text("chat".to_owned()))
    );
    let chat = ChatParking {
        counter: Arc::clone(&tokens),
        deferred: Some(Arc::clone(&parking)),
    };
    let logged = logged_request(&server, caller.logging.as_ref(), Some(chat))
        .unwrap()
        .unwrap();
    let held = logged.parking.unwrap();
    assert!(Arc::ptr_eq(&held.counter, &tokens));
    assert!(Arc::ptr_eq(&held.deferred.unwrap(), &parking));
}

#[rstest]
#[case::no_event_hook(None, true)]
#[case::no_stream_parts(Some(post_call()), false)]
#[tokio::test]
async fn parking_without_an_active_post_call_guardrail_arms_nothing(
    #[case] event_hook: Option<LitellmParamsMode>,
    #[case] parts: bool,
) {
    let (server, _hooked) = guarded(event_hook, parts, Ok(None)).await;
    let state = request_state();
    let caller = caller_over(&server, &state);
    let parking = chat_parking(&caller, &counter(&server), &api_key())
        .await
        .unwrap();
    assert!(parking.is_none());
    assert!(lock(&state).parked.on_complete.is_none());
}

#[tokio::test]
async fn parking_bills_the_failure_row_through_the_servers_cost_slot() {
    let (server, _hooked) = guarded(Some(post_call()), true, Ok(None)).await;
    let state = request_state();
    let caller = caller_over(&server, &state);
    let parking = chat_parking(&caller, &counter(&server), &api_key())
        .await
        .unwrap()
        .expect("a post_call guardrail arms the stream");
    let reply: Json = serde_json::from_str(GPT_4O_REPLY).unwrap();
    assert!(lock(&state).park_assembled(reply, None));
    let parked: &dyn ParkedStreamLogging = parking.as_ref();
    assert!(discard_for_failure(
        Some(parked),
        &StreamWrapError::from(blocked())
    ));
    let details = lock(&state).model_call_details.clone();
    assert!(details.contains_key("combined_usage_object"));
    let Some(Json::Number(cost)) = details.get("response_cost") else {
        panic!("the failure row carries no response cost");
    };
    assert!(
        cost.as_f64().is_some_and(|charged| charged > 0.0_f64),
        "charged: {cost}"
    );
}

fn upstream_frames() -> BoxStream<'static, Result<Vec<u8>, HttpError>> {
    let frames = [FIRST, LAST, DONE].map(|frame| Ok(frame.as_bytes().to_vec()));
    stream::iter(frames).boxed()
}

#[tokio::test]
async fn parking_a_blocked_stream_runs_the_hook_once_and_leaves_nothing_armed() {
    let (server, hooked) = guarded(Some(post_call()), true, Err(blocked())).await;
    let state = request_state();
    let request = ChatRequest::parse(
        br#"{"model":"chat","messages":[{"role":"user","content":"hi"}],"stream":true}"#,
    )
    .unwrap();
    let headers = HeaderMap::new();
    let input = ChatStreamInput {
        upstream: upstream_frames(),
        upstream_headers: &headers,
        caller: caller_over(&server, &state),
        deployment: server.executor.deployments.first().unwrap(),
        request: &request,
        executor: Arc::clone(&server.executor),
        call_id: "call-parking",
        now: SystemTime::now,
        counter: counter(&server),
    };
    let body: Vec<_> = Box::pin(chat_stream(input)).await.unwrap().collect().await;
    assert!(body.iter().all(Result::is_ok));
    drop(body);
    drain_tasks(&server).await;
    assert_eq!(hooked.calls(), 1);
    let held = lock(&state);
    assert!(held.parked.on_complete.is_none());
    assert!(held.parked.assembled.is_none());
    let Some(Json::Object(metadata)) = held.model_call_details.get("metadata") else {
        panic!("the deferred run left no metadata");
    };
    assert_eq!(metadata.get("guardrail_blocked"), Some(&Json::Bool(true)));
}
