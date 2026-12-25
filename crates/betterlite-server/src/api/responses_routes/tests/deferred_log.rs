use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use betterlite_config::loader::ConfigLoader;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::api::responses_create_http::service::StreamSetup;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_openai::api::responses_event_records::records::ResponsesAPIStreamingResponse;
use indexmap::IndexMap;

use super::super::answer::RequestLog;
use super::super::stream::state::stream_state;
use super::super::stream::success::log_terminal;
use super::RESPONSE;
use crate::api::anthropic_messages_routes::tests::support::{CALL_ID, logging_state};
use crate::app::inference::success_logging::SuccessExit;
use crate::pre_call::route_type::RouteType;
use crate::proxy_logging::deferred_stream::tests::server::{
    GUARD, arm_native, fire_deferred, fired_and_run, guard_post_call, job_parked,
    record_guardrail_run, recorded_runtime,
};
use crate::routes::chat::call_hooks::tests::drain_tasks;
use crate::routes::tests::state_for;
use crate::state::ServerState;

fn served_state() -> Arc<ServerState> {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("model_list:\n  - model_name: gpt-4o\n    litellm_params: {model: openai/gpt-4o, api_key: sk-provider}\n")
    .unwrap();
    state_for(&config)
}

// the billed response.completed event the live iterator hands _log_completed_response
fn completed() -> ResponsesAPIStreamingResponse {
    let event =
        format!(r#"{{"type":"response.completed","sequence_number":1,"response":{RESPONSE}}}"#);
    let body: IndexMap<String, Json> = serde_json::from_str(&event).unwrap();
    transcode(&body).unwrap()
}

// the terminal event of one create stream reaching the iterator's success log over the request's state
async fn log_completed(state: &ServerState, request: &Arc<Mutex<LoggingState>>) {
    let log = RequestLog {
        state: Arc::clone(request),
        exit: SuccessExit::for_server(state).unwrap(),
        bridged: Arc::new(Mutex::new(None)),
        cache: None,
    };
    let setup = StreamSetup {
        model: String::from("gpt-4o"),
        custom_llm_provider: String::from("openai"),
        litellm_metadata: None,
        request_data: None,
        call_type: Some(String::from("aresponses")),
    };
    let mut stream = stream_state(&setup, state.shared.http.tracker.clone());
    log_terminal(&log, &mut stream, completed(), &state.executor.redactor).await;
}

#[tokio::test]
async fn responses_deferred_log_an_armed_stream_logs_once_after_the_fire_with_the_guardrail_run() {
    let state = served_state();
    let (seen, runtime) = recorded_runtime(&state);
    guard_post_call(&state);
    let request = Arc::new(Mutex::new(logging_state()));
    let parking = arm_native(&state, &runtime, &request, RouteType::Responses)
        .await
        .expect("a post_call guardrail arms the stream");
    log_completed(&state, &request).await;
    drain_tasks(&state).await;
    assert!(
        seen.logged().is_empty(),
        "the armed stream waits for the fire"
    );
    assert!(job_parked(&parking), "the terminal event parks its log");
    record_guardrail_run(&request);
    fire_deferred(&state, &request, &parking);
    fired_and_run(&state, &runtime).await;
    assert!(!job_parked(&parking), "the fire takes the parked log");
    assert_eq!(runtime.worker.stats().accepted, 1);
    let logged = seen.logged();
    assert_eq!(logged.len(), 1, "{logged:?}");
    assert_eq!(logged[0].call_id, CALL_ID);
    assert_eq!(logged[0].guardrails, vec![GUARD.to_owned()]);
    let response = serde_json::to_string(&logged[0].response).unwrap();
    assert!(response.contains("resp_a"), "{response}");
}

#[tokio::test]
async fn responses_deferred_log_without_a_post_call_guardrail_the_stream_logs_at_its_end() {
    let state = served_state();
    let (seen, runtime) = recorded_runtime(&state);
    let request = Arc::new(Mutex::new(logging_state()));
    let armed = arm_native(&state, &runtime, &request, RouteType::Responses).await;
    assert!(armed.is_none());
    log_completed(&state, &request).await;
    drain_tasks(&state).await;
    let logged = seen.logged();
    assert_eq!(logged.len(), 1, "{logged:?}");
    assert_eq!(logged[0].call_id, CALL_ID);
    assert!(logged[0].guardrails.is_empty());
    assert_eq!(runtime.worker.stats().accepted, 0);
}
