#![cfg(test)]

use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use axum::http::Method;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_destination::model::ModelDefaults;
use betterlite_core::api::response_id_codecs::response::build_response_id;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve_each;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::LoggerEvent;
use betterlite_logging::registry::Registration;
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_logging::registry::sink::CallbackSink;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use rstest::rstest;

use super::failure_cases::FailingPreCall;
use super::harness::{
    Answer, CANCEL_BODY, DELETE_BODY, GET_BODY, ITEMS_BODY, PROVIDER_BUSY, config, error_member,
    exchange, master_config, no_cache_store, polling_router, provider_request, read_state,
    routed_state, router_for, send,
};
use super::router_cases::by_id_rig;
use crate::api::responses_read_routes::processor::{ResponsesProcessor, ServerProcessor};
use crate::app::inference::success_logging::tests::recording::{SeenSuccesses, record_successes};
use crate::auth::auth_key_lookup::tests::master_caller;
use crate::pre_call::failure::PreCallFailure;
use crate::proxy_logging::state::callbacks::install_hooks_service;
use crate::proxy_logging::testing::RecordingProxyHooks;
use crate::routes::chat::call_hooks::tests::drain_tasks;
use crate::routes::tests::state_for;
use crate::state::ServerState;

const JSON: [(&str, &str); 1] = [("content-type", "application/json")];

// the request's success logger, its failure logger and the proxy callback's failure hook
struct Logs {
    successes: Arc<SeenSuccesses>,
    failures: Arc<Failed>,
    hooks: Arc<RecordingProxyHooks>,
}

// the call id of each failure event the logger got
#[derive(Default)]
struct Failed(Mutex<Vec<Option<String>>>);

#[async_trait]
impl CallbackLogger for Failed {
    fn callback_name(&self) -> &'static str {
        "failed_reads"
    }

    async fn async_log_failure_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        let call_id = event.payload.litellm_call_id.clone();
        self.0.lock().unwrap().push(call_id);
        Ok(())
    }
}

fn record(server: &Arc<ServerState>) -> Logs {
    let successes = Arc::new(SeenSuccesses::default());
    record_successes(server, &successes);
    let hooks = Arc::new(RecordingProxyHooks::default());
    install_hooks_service(
        &server.shared.proxy_logging,
        Arc::<RecordingProxyHooks>::clone(&hooks),
    );
    let failures = Arc::new(Failed::default());
    let registered = server.shared.callbacks.write().unwrap().register(
        CallbackIdentity {
            class_name: "Failed".to_owned(),
            attributes: IndexMap::new(),
        },
        CallbackSink::Logger(Arc::<Failed>::clone(&failures)),
        CallbackList::Failure,
    );
    assert_eq!(registered, Registration::Registered);
    Logs {
        successes,
        failures,
        hooks,
    }
}

async fn read(method: Method, suffix: &str, status: u16, reply: &str) -> (Answer, Logs) {
    let (router, second, encoded, server) = by_id_rig().await;
    let logs = record(&server);
    let path = format!("/v1/responses/{encoded}{suffix}");
    let request = provider_request(method, &path, "{}", &master_caller(), "read-call");
    let (answer, _call) = exchange(&router, request, &second, status, reply).await;
    drain_tasks(&server).await;
    (answer, logs)
}

#[rstest]
#[case::get(Method::GET, "", GET_BODY, Some("resp_ok"))]
#[case::cancel(Method::POST, "/cancel", CANCEL_BODY, Some("resp_cancelled"))]
#[case::delete(Method::DELETE, "", DELETE_BODY, None)]
#[case::input_items(Method::GET, "/input_items", ITEMS_BODY, Some("item_1"))]
#[tokio::test]
async fn read_log_a_served_read_logs_one_success(
    #[case] method: Method,
    #[case] suffix: &str,
    #[case] reply: &str,
    #[case] payload: Option<&str>,
) {
    let (answer, logs) = read(method, suffix, 200, reply).await;
    assert_eq!(answer.status, 200);
    let logged = logs.successes.logged();
    assert_eq!(logged.len(), 1);
    assert_eq!(logged[0].call_id, "read-call");
    match payload {
        Some(id) => {
            let logged_reply = serde_json::to_string(&logged[0].response).unwrap();
            assert!(logged_reply.contains(id), "{logged_reply}");
        }
        None => assert!(matches!(logged[0].response, None | Some(Json::Null))),
    }
    let group = logged[0].litellm_metadata.get("model_group");
    assert_eq!(group, Some(&Json::Text(String::from("second-group"))));
    assert!(logs.failures.0.lock().unwrap().is_empty());
}

// the first attempt answers 500 and the retry 200, so the one logging object sees a failure and then the success
#[tokio::test]
async fn read_log_a_retried_get_logs_one_failure_then_one_success_under_one_call_id() {
    let busy = reply("500 Internal Server Error", &JSON, PROVIDER_BUSY);
    let upstream = serve_each(vec![busy, reply("200 OK", &JSON, GET_BODY)]).unwrap();
    let yaml = format!(
        "model_list:\n  - model_name: only-group\n    litellm_params: {{model: openai/only-model, api_base: 'http://{}/v1', api_key: sk-only}}\n    model_info: {{id: dep-a}}\ngeneral_settings:\n  master_key: sk-master\nrouter_settings:\n  num_retries: 1\n  retry_after: 0\n",
        upstream.address
    );
    let server = routed_state(&config(&yaml));
    let logs = record(&server);
    let processor: Arc<dyn ResponsesProcessor> = Arc::new(ServerProcessor {
        state: Arc::clone(&server),
    });
    let (state, _recorder) = read_state(
        &server,
        ModelDefaults::default(),
        processor,
        no_cache_store(),
    );
    let encoded = build_response_id(Some("openai"), Some("dep-a"), "resp_upstream");
    let path = format!("/v1/responses/{encoded}");
    let request = provider_request(Method::GET, &path, "{}", &master_caller(), "read-call");
    let answer = send(&router_for(state), request).await;
    drain_tasks(&server).await;
    assert_eq!(answer.status, 200);
    let failed = logs.failures.0.lock().unwrap();
    assert_eq!(failed.as_slice(), [Some(String::from("read-call"))]);
    let logged = logs.successes.logged();
    assert_eq!(logged.len(), 1);
    assert_eq!(logged[0].call_id, "read-call");
    let group = logged[0].litellm_metadata.get("model_group");
    assert_eq!(group, Some(&Json::Text(String::from("only-group"))));
    assert!(logs.hooks.handed_failures().is_empty());
}

// the pre-call step refuses before the route shares a logging object: the failure hook runs once on an HTTPException and nothing is logged as served
#[tokio::test]
async fn read_log_a_pre_call_refusal_runs_the_failure_hook_once() {
    let server = state_for(&master_config());
    let logs = record(&server);
    let processor: Arc<dyn ResponsesProcessor> = Arc::new(ServerProcessor {
        state: Arc::clone(&server),
    });
    let (mut state, _recorder) = read_state(
        &server,
        ModelDefaults::default(),
        processor,
        no_cache_store(),
    );
    state.pre_call = Arc::new(FailingPreCall {
        failure: PreCallFailure::Http {
            status: 403,
            detail: JsonValue::String(String::from("forbidden")),
        },
    });
    let request = provider_request(
        Method::GET,
        "/v1/responses/resp_pre",
        "{}",
        &master_caller(),
        "read-call",
    );
    let answer = send(&router_for(state), request).await;
    drain_tasks(&server).await;
    assert_eq!(answer.status, 403);
    assert_eq!(
        error_member(&answer.json(), "type"),
        JsonValue::String(String::from("permission_error"))
    );
    assert_eq!(logs.hooks.handed_failures().len(), 1);
    assert!(logs.successes.logged().is_empty());
}

#[tokio::test]
async fn read_log_an_upstream_404_logs_one_failure_and_runs_the_hook_once() {
    let (answer, logs) = read(Method::GET, "", 404, PROVIDER_BUSY).await;
    assert_eq!(answer.status, 404);
    let failed = logs.failures.0.lock().unwrap();
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].as_deref(), Some("read-call"));
    assert_eq!(logs.hooks.handed_failures().len(), 1);
    assert_eq!(logs.hooks.failure_logging().len(), 1);
    assert!(logs.successes.logged().is_empty());
}

#[tokio::test]
async fn read_log_a_polling_id_logs_nothing() {
    let server = state_for(&master_config());
    let logs = record(&server);
    let (router, _fake) = polling_router(&server, no_cache_store());
    let path = "/v1/responses/litellm_poll_absent";
    let request = provider_request(Method::GET, path, "{}", &master_caller(), "poll-call");
    let answer = send(&router, request).await;
    assert_eq!(answer.status, 500);
    drain_tasks(&server).await;
    assert!(logs.successes.logged().is_empty());
    assert!(logs.failures.0.lock().unwrap().is_empty());
}
