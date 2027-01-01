#![cfg(test)]

use std::sync::{Arc, Mutex, PoisonError};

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
    Answer, CANCEL_BODY, DELETE_BODY, GET_BODY, ITEMS_BODY, PROVIDER_BUSY, config, detail_text,
    error_member, exchange, master_config, no_cache_store, polling_router, provider_request,
    read_state, routed_state, router_for, send,
};
use super::router_cases::by_id_rig;
use crate::api::responses_read_routes::processor::{ResponsesProcessor, ServerProcessor};
use crate::app::inference::success_logging::tests::recording::{SeenSuccesses, record_successes};
use crate::auth::auth_key_lookup::tests::master_caller;
use crate::guardrails::callback_caps::errors::HttpException;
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
    failures: Arc<Seen>,
    hooks: Arc<RecordingProxyHooks>,
}

#[derive(Clone)]
struct Event {
    kind: &'static str,
    call_id: Option<String>,
    metadata: IndexMap<String, Json>,
}

// each event the logger got, in the order it arrived
#[derive(Default)]
struct Seen(Mutex<Vec<Event>>);

impl Seen {
    fn push(&self, kind: &'static str, event: &LoggerEvent) {
        let mut events = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        events.push(Event {
            kind,
            call_id: event.payload.litellm_call_id.clone(),
            metadata: IndexMap::clone(&event.litellm_metadata),
        });
    }

    fn events(&self) -> Vec<Event> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl CallbackLogger for Seen {
    fn callback_name(&self) -> &'static str {
        "seen_reads"
    }

    async fn async_log_success_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        self.push("success", &event);
        Ok(())
    }

    async fn async_log_failure_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        self.push("failure", &event);
        Ok(())
    }
}

// the proxy callback's failure hook and the failure logger, both on the server's wiring
fn watch_failures(server: &Arc<ServerState>, seen: &Arc<Seen>) -> Arc<RecordingProxyHooks> {
    let hooks = Arc::new(RecordingProxyHooks::default());
    install_hooks_service(
        &server.shared.proxy_logging,
        Arc::<RecordingProxyHooks>::clone(&hooks),
    );
    let registered = server.shared.callbacks.write().unwrap().register(
        CallbackIdentity {
            class_name: "Seen".to_owned(),
            attributes: IndexMap::new(),
        },
        CallbackSink::Logger(Arc::<Seen>::clone(seen)),
        CallbackList::Failure,
    );
    assert_eq!(registered, Registration::Registered);
    hooks
}

fn record(server: &Arc<ServerState>) -> Logs {
    let successes = Arc::new(SeenSuccesses::default());
    record_successes(server, &successes);
    let failures = Arc::new(Seen::default());
    let hooks = watch_failures(server, &failures);
    Logs {
        successes,
        failures,
        hooks,
    }
}

async fn read(method: Method, suffix: &str, status: u16, body: &str) -> (Answer, Logs) {
    let (router, second, encoded, server) = by_id_rig().await;
    let logs = record(&server);
    let path = format!("/v1/responses/{encoded}{suffix}");
    let request = provider_request(method, &path, "{}", &master_caller(), "read-call");
    let (answer, _call) = exchange(&router, request, &second, status, body).await;
    drain_tasks(&server).await;
    (answer, logs)
}

fn text(value: &str) -> Json {
    Json::Text(value.to_owned())
}

// the router's model_group is the decoded deployment id, and the configured name sits beside it
fn assert_router_metadata(metadata: &IndexMap<String, Json>, deployment: &str, name: &str) {
    assert_eq!(metadata.get("model_group"), Some(&text(deployment)));
    assert_eq!(metadata.get("deployment_model_name"), Some(&text(name)));
}

#[rstest]
#[case::get(Method::GET, "", GET_BODY, Some(("resp_ok", "gpt-4o-mini")))]
#[case::cancel(Method::POST, "/cancel", CANCEL_BODY, Some(("resp_cancelled", "gpt-4o-mini")))]
#[case::delete(Method::DELETE, "", DELETE_BODY, None)]
#[tokio::test]
async fn read_log_a_served_read_logs_one_success(
    #[case] method: Method,
    #[case] suffix: &str,
    #[case] body: &str,
    #[case] answered: Option<(&str, &str)>,
) {
    let (answer, logs) = read(method, suffix, 200, body).await;
    assert_eq!(answer.status, 200);
    let logged = logs.successes.logged();
    assert_eq!(logged.len(), 1);
    assert_eq!(logged[0].call_id, "read-call");
    match answered {
        Some((id, model)) => {
            let shown = serde_json::to_value(&logged[0].response).unwrap();
            let encoded = build_response_id(Some("openai"), Some("dep-b"), id);
            assert_eq!(shown["id"], JsonValue::String(encoded));
            assert_eq!(shown["model"], JsonValue::String(model.to_owned()));
        }
        None => assert!(matches!(logged[0].response, None | Some(Json::Null))),
    }
    assert_router_metadata(&logged[0].litellm_metadata, "dep-b", "second-group");
    assert!(logs.failures.events().is_empty());
}

#[tokio::test]
async fn read_log_an_input_items_read_logs_the_answered_page() {
    let (answer, logs) = read(Method::GET, "/input_items", 200, ITEMS_BODY).await;
    assert_eq!(answer.status, 200);
    let logged = logs.successes.logged();
    assert_eq!(logged.len(), 1);
    assert_eq!(logged[0].call_id, "read-call");
    let page = serde_json::to_value(&logged[0].response).unwrap();
    assert_eq!(page["object"], JsonValue::String("list".to_owned()));
    assert_eq!(
        page["data"][0]["id"],
        JsonValue::String("item_1".to_owned())
    );
    assert!(logs.failures.events().is_empty());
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
    let seen = Arc::new(Seen::default());
    record_successes(&server, &seen);
    let hooks = watch_failures(&server, &seen);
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
    let events = seen.events();
    let order: Vec<&str> = events.iter().map(|event| event.kind).collect();
    assert_eq!(order, ["failure", "success"]);
    assert!(
        events
            .iter()
            .all(|event| event.call_id.as_deref() == Some("read-call"))
    );
    assert_router_metadata(&events[0].metadata, "dep-a", "only-group");
    assert_router_metadata(&events[1].metadata, "dep-a", "only-group");
    assert!(hooks.handed_failures().is_empty());
}

#[tokio::test]
async fn read_log_an_upstream_404_logs_one_failure_and_runs_the_hook_once() {
    let (answer, logs) = read(Method::GET, "", 404, PROVIDER_BUSY).await;
    assert_eq!(answer.status, 404);
    let failed = logs.failures.events();
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].call_id.as_deref(), Some("read-call"));
    assert_eq!(logs.hooks.handed_failures().len(), 1);
    let handed = logs.hooks.failure_logging();
    assert_eq!(handed.len(), 1);
    let details = handed[0].details();
    let stored = details.standard_logging_object.unwrap();
    assert_eq!(stored["litellm_call_id"].as_str(), Some("read-call"));
    let params = details.optional_params.unwrap();
    assert_eq!(
        params.get("response_id"),
        Some(&JsonValue::String("resp_upstream".to_owned()))
    );
    assert!(logs.successes.logged().is_empty());
}

// the pre-call step refuses before the route shares a logging object, so the hook runs on an HTTPException with no request state
async fn refused_read(server: &Arc<ServerState>) -> Answer {
    let processor: Arc<dyn ResponsesProcessor> = Arc::new(ServerProcessor {
        state: Arc::clone(server),
    });
    let (mut state, _recorder) = read_state(
        server,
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
    drain_tasks(server).await;
    answer
}

#[tokio::test]
async fn read_log_a_pre_call_refusal_runs_the_failure_hook_once() {
    let server = state_for(&master_config());
    let logs = record(&server);
    let answer = refused_read(&server).await;
    assert_eq!(answer.status, 403);
    let body = answer.json();
    assert_eq!(
        error_member(&body, "type"),
        JsonValue::String(String::from("permission_error"))
    );
    assert_eq!(error_member(&body, "param"), JsonValue::Null);
    assert_eq!(
        error_member(&body, "code"),
        JsonValue::String(String::from("403"))
    );
    assert_eq!(logs.hooks.handed_failures().len(), 1);
    let handed = logs.hooks.failure_logging();
    assert!(
        handed
            .iter()
            .all(|logging| logging.details().standard_logging_object.is_none())
    );
    assert!(logs.successes.logged().is_empty());
}

#[tokio::test]
async fn read_log_a_failure_callback_replaces_a_pre_call_refusal() {
    let server = state_for(&master_config());
    let logs = record(&server);
    logs.hooks.set_failure(Some(HttpException {
        status: 418,
        detail: "replaced".to_owned(),
    }));
    let answer = refused_read(&server).await;
    assert_eq!(answer.status, 418);
    assert_eq!(detail_text(&answer), "replaced");
    assert_eq!(logs.hooks.handed_failures().len(), 1);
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
    assert!(logs.failures.events().is_empty());
}
