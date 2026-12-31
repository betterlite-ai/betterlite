use std::net::SocketAddr;
use std::sync::Arc;

use axum::extract::FromRequestParts as _;
use axum::http::Request;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve_each;
use betterlite_logging::logging_state::events::{LoggingEvent, should_run_logging};
use betterlite_models::decisions::Json;
use betterlite_router::cooldown_policy::failed_call::CallWindow;
use betterlite_router_ports::completion_ports::fallback_cooldown::LoggedFallbacks;
use betterlite_router_ports::completion_ports::fallbacks::FallbacksAdapter;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::router_completion::RouterCompletion;
use chrono::{DateTime, TimeDelta, Utc};
use rstest::rstest;

use super::cooldown_selection::cooldown_state;
use super::{
    ANSWER_JSON, Inputs, json, json_request, model_of, object_fields, proxy_seam, router_completion,
};
use crate::api::request_intake::{self, IntakeCaller};
use crate::app::inference::attempt_metadata::tests::logging;
use crate::app::inference::router_completion::assemble_completion;
use crate::state::ServerState;

const SERVER_ERROR: &str = r#"{"error":{"message":"failed","type":"server_error"}}"#;
const BAD_KEY: &str = r#"{"error":{"message":"invalid key","type":"invalid_request_error","code":"invalid_api_key"}}"#;
const PRIMARY: &str = r#"{"model":"primary","messages":[{"role":"user","content":"hi"}]}"#;
const BACKUP: &str = r#"{"model":"backup","messages":[{"role":"user","content":"hi"}]}"#;
const HEADERS: [(&str, &str); 1] = [("content-type", "application/json")];

fn config(address: SocketAddr) -> String {
    format!(
        "model_list:
  - model_name: primary
    model_info: {{id: dep-primary}}
    litellm_params: {{model: openai/gpt-4o, api_base: 'http://{address}/v1', api_key: primary-key}}
  - model_name: backup
    model_info: {{id: dep-backup}}
    litellm_params: {{model: openai/gpt-4o-mini, api_base: 'http://{address}/v1', api_key: backup-key}}
router_settings:
  num_retries: 0
  cooldown_time: 30.0
  fallbacks: [{{primary: [backup]}}]
"
    )
}

#[tokio::test]
async fn fallback_cooldown_counts_the_failed_backup_once_and_blocks_the_next_pick() {
    let upstream = serve_each(vec![
        reply("500 Internal Server Error", &HEADERS, SERVER_ERROR),
        reply("401 Unauthorized", &HEADERS, BAD_KEY),
    ])
    .unwrap();
    let state = cooldown_state(&config(upstream.address));
    let completion = router_completion(&state).unwrap().completion;
    let handle = logging(0.0_f64);
    let error = completion
        .acompletion(json_request(PRIMARY), Some(&handle), None)
        .await
        .err()
        .unwrap();
    let requests = upstream.finish().unwrap();
    assert_eq!(model_of(&json_request(&requests[0].body)), "gpt-4o");
    assert_eq!(model_of(&json_request(&requests[1].body)), "gpt-4o-mini");
    assert_eq!(error.class.metadata().status_code, 500);
    assert_eq!(error.failed_deployment_id.as_deref(), Some("dep-primary"));
    assert!(!should_run_logging(
        &handle.state.lock().unwrap(),
        LoggingEvent::AsyncFailure
    ));
    let runtime = state.token_limits.as_ref().unwrap();
    let ids = [String::from("dep-backup")];
    assert_eq!(runtime.counters.failures_for_minute("dep-backup"), 1);
    assert_eq!(runtime.cooldowns.local_cooling_ids(&ids).unwrap(), ids);
    let blocked = completion
        .acompletion(json_request(BACKUP), None, None)
        .await
        .err()
        .unwrap();
    let facts = blocked.no_deployment.unwrap();
    assert_eq!(facts.error_type, "all_deployments_in_cooldown");
    assert_eq!(facts.cooldown_time.to_bits(), 30.0_f64.to_bits());
}

#[tokio::test]
async fn fallback_cooldown_rejected_override_leaves_the_configured_backup_available() {
    let upstream = serve_each(vec![
        reply("500 Internal Server Error", &HEADERS, SERVER_ERROR),
        reply("401 Unauthorized", &HEADERS, BAD_KEY),
        reply("200 OK", &HEADERS, ANSWER_JSON),
    ])
    .unwrap();
    let source = config(upstream.address)
        .replace("[backup]", "[{model: backup, api_key: invalid-override}]");
    let state = cooldown_state(&source);
    let completion = router_completion(&state).unwrap().completion;
    let handle = logging(0.0_f64);
    let error = completion
        .acompletion(json_request(PRIMARY), Some(&handle), None)
        .await
        .err()
        .unwrap();
    assert_eq!(error.class.metadata().status_code, 500);
    {
        let logged = handle.state.lock().unwrap();
        let info = object_fields(&logged.litellm_params["model_info"]);
        assert_eq!(info["original_model_id"], json(r#""dep-backup""#));
        assert_ne!(info["id"], info["original_model_id"]);
    }
    let runtime = state.token_limits.as_ref().unwrap();
    assert_eq!(runtime.counters.failures_for_minute("dep-backup"), 0);
    completion
        .acompletion(json_request(BACKUP), None, None)
        .await
        .unwrap();
    let sent = upstream.finish().unwrap();
    assert!(sent[1].head.contains("Bearer invalid-override"));
    assert!(sent[2].head.contains("Bearer backup-key"));
}

// Advance just the fallback trigger's clock. The real HTTP calls keep a generous deadline.
fn after_deadline(state: &Arc<ServerState>) -> RouterCompletion {
    let seam = proxy_seam(state).unwrap();
    let mut router = assemble_completion(state, &seam)
        .unwrap()
        .assembled
        .completion;
    let mut ports = Arc::into_inner(router.parts).unwrap();
    let inputs = Inputs::load(state, &seam).unwrap();
    let walk = FallbacksAdapter {
        source: seam.router,
        config: Arc::new(inputs.fallbacks_config(state, seam.config)),
    };
    ports.fallbacks = Arc::new(LoggedFallbacks {
        walk,
        service: Arc::clone(&seam.runtime.unwrap().cooldowns),
        clock: || Utc::now().checked_add_signed(TimeDelta::hours(2)).unwrap(),
    });
    router.parts = Arc::new(ports);
    router
}

async fn intake_request(state: &ServerState, header: Option<&str>) -> RequestMap {
    let mut builder = Request::post("/v1/chat/completions");
    if let Some(value) = header {
        builder = builder.header("x-litellm-timeout", value);
    }
    let (mut parts, ()) = builder.body(()).unwrap().into_parts();
    let caller = IntakeCaller::from_request_parts(&mut parts, &())
        .await
        .unwrap();
    let mut body = json_request(PRIMARY);
    // Intake strips a caller's attempt to set this internal flag directly.
    body.insert("client_side_timeout".to_owned(), Json::Bool(true));
    let intake = request_intake::run(state, &caller, &serde_json::to_vec(&body).unwrap()).unwrap();
    assert_eq!(intake.backend.client_side_timeout, header.is_some());
    intake.data
}

fn assert_deadline(handle: &LoggingHandle, header: bool, before: DateTime<Utc>) {
    let logged = handle.state.lock().unwrap();
    assert_eq!(
        logged.litellm_params["client_side_timeout"],
        Json::Bool(header)
    );
    let limit = if header { "3600.0" } else { "1800.0" };
    assert_eq!(logged.litellm_params["timeout"], json(limit));
    let window = CallWindow::from_logging(&logged, None);
    assert!(window.started.unwrap() >= before);
}

#[rstest]
#[case::caller_deadline(Some("3600"), true, 0)]
#[case::early_provider_timeout(Some("3600"), false, 1)]
#[case::router_deadline(None, true, 1)]
#[tokio::test]
async fn fallback_cooldown_distinguishes_the_callers_deadline_from_a_provider_408(
    #[case] header: Option<&str>,
    #[case] elapsed: bool,
    #[case] expected: i64,
) {
    let upstream = serve_each(vec![
        reply("500 Internal Server Error", &HEADERS, SERVER_ERROR),
        reply(
            "408 Request Timeout",
            &HEADERS,
            r#"{"error":{"message":"provider timeout","type":"timeout"}}"#,
        ),
    ])
    .unwrap();
    let source = format!(
        "{}  allowed_fails: 0\n  timeout: 1800\n",
        config(upstream.address)
    );
    let state = cooldown_state(&source);
    let completion = if elapsed {
        after_deadline(&state)
    } else {
        router_completion(&state).unwrap().completion
    };
    let request = intake_request(&state, header).await;
    let handle = logging(0.0_f64);
    let before = Utc::now();
    let error = completion
        .acompletion(request, Some(&handle), None)
        .await
        .err()
        .unwrap();
    assert_eq!(error.class.metadata().status_code, 500);
    let sent = upstream.finish().unwrap();
    assert_eq!(model_of(&json_request(&sent[1].body)), "gpt-4o-mini");
    let runtime = state.token_limits.as_ref().unwrap();
    assert_eq!(runtime.counters.failures_for_minute("dep-backup"), expected);
    let ids = [String::from("dep-backup")];
    let cooling = runtime.cooldowns.local_cooling_ids(&ids).unwrap();
    assert_eq!(cooling.is_empty(), expected == 0);
    assert_deadline(&handle, header.is_some(), before);
}
