use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use axum::body::Body;
use axum::http::Request;
use axum::http::header::{HeaderName, HeaderValue};
use betterlite_config::sections::settings::JsonValue;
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
use tokio::sync::Notify;
use tower::ServiceExt as _;

use super::{
    ANSWER, Fixture, Held, HookBehavior, Mutation, answer, edit_request, executor, header_of, load,
};
use crate::app::inference::success_logging::tests::guarded::guard_post_call;
use crate::app::inference::success_logging::tests::recording::record_successes;
use crate::pre_call::failure::PreCallFailure;
use crate::proxy_logging::state::callbacks::install_hooks_service;
use crate::proxy_logging::testing::RecordingProxyHooks;
use crate::routes::chat::call_hooks::tests::drain_tasks;

const HEADERS: [(&str, &str); 1] = [("content-type", "application/json")];
const CALL_ID: &str = "edit-call";
const FAILED: &str = r#"{"error":{"message":"provider failed","type":"server_error"}}"#;

// what each success event carries, and the call id of each failure event
struct Success {
    call_id: Option<String>,
    model_id: Option<String>,
    response: Option<Json>,
}

#[derive(Default)]
struct Served {
    successes: Mutex<Vec<Success>>,
    failures: Mutex<Vec<Option<String>>>,
}

#[async_trait]
impl CallbackLogger for Served {
    fn callback_name(&self) -> &'static str {
        "served_edits"
    }

    async fn async_log_success_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        let payload = &event.payload;
        let served = Success {
            call_id: payload.litellm_call_id.clone(),
            model_id: payload.model_id.clone(),
            response: payload.response.clone(),
        };
        let mut logged = self
            .successes
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        logged.push(served);
        Ok(())
    }

    async fn async_log_failure_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        let mut logged = self.failures.lock().unwrap_or_else(PoisonError::into_inner);
        logged.push(event.payload.litellm_call_id.clone());
        Ok(())
    }
}

fn edit_fixture(address: SocketAddr) -> Fixture {
    let config = load(&format!(
        "model_list:
  - model_name: art
    model_info: {{id: edited}}
    litellm_params: {{model: openai/gpt-image-1, api_base: 'http://{address}/v1', api_key: sk-upstream}}
router_settings: {{num_retries: 0}}"
    ));
    Fixture::new(&config, executor(&config))
}

fn art_edit() -> Request<Body> {
    let mut request = edit_request(
        "/images/edits",
        &[
            ("model", None, "art"),
            ("prompt", None, "paint"),
            ("image", Some("new.png"), "original"),
        ],
    );
    request.headers_mut().insert(
        HeaderName::from_static("x-litellm-call-id"),
        HeaderValue::from_static(CALL_ID),
    );
    request
}

#[tokio::test]
async fn edit_log_a_served_edit_reaches_the_success_logger_once_with_the_pre_call_id() {
    let upstream = serve_each(vec![reply("200 OK", &HEADERS, ANSWER)]).unwrap();
    let fixture = edit_fixture(upstream.address);
    let served = Arc::new(Served::default());
    record_successes(&fixture.server, &served);
    let answered = answer(fixture.router.clone().oneshot(art_edit()).await.unwrap()).await;
    assert_eq!(answered.status, 200, "{:?}", answered.body);
    drain_tasks(&fixture.server).await;
    let logged = served
        .successes
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let call_id = header_of(&answered.headers, "x-litellm-call-id");
    assert_eq!(call_id.as_deref(), Some(CALL_ID));
    assert_eq!(logged.len(), 1);
    assert_eq!(logged[0].call_id.as_deref(), Some(CALL_ID));
    assert_eq!(logged[0].model_id.as_deref(), Some("edited"));
}

#[tokio::test]
async fn edit_log_a_failed_edit_reaches_the_failure_logger_and_the_failure_hook_once() {
    let upstream = serve_each(vec![reply("500 Failed", &HEADERS, FAILED)]).unwrap();
    let fixture = edit_fixture(upstream.address);
    let hooks = Arc::new(RecordingProxyHooks::default());
    install_hooks_service(
        &fixture.server.shared.proxy_logging,
        Arc::<RecordingProxyHooks>::clone(&hooks),
    );
    let served = Arc::new(Served::default());
    record_successes(&fixture.server, &served);
    let registered = fixture.server.shared.callbacks.write().unwrap().register(
        CallbackIdentity {
            class_name: "Served".to_owned(),
            attributes: IndexMap::new(),
        },
        CallbackSink::Logger(Arc::<Served>::clone(&served)),
        CallbackList::Failure,
    );
    assert_eq!(registered, Registration::Registered);
    let answered = answer(fixture.router.clone().oneshot(art_edit()).await.unwrap()).await;
    assert_eq!(answered.status, 500, "{:?}", answered.body);
    drain_tasks(&fixture.server).await;
    let failed = served.failures.lock().unwrap();
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].as_deref(), Some(CALL_ID));
    assert_eq!(hooks.handed_failures().len(), 1);
    let handed = hooks.failure_logging();
    assert_eq!(handed.len(), 1);
    let stored = handed[0].details().standard_logging_object.unwrap();
    assert_eq!(stored["litellm_call_id"].as_str(), Some(CALL_ID));
    assert!(served.successes.lock().unwrap().is_empty());
}

#[tokio::test]
async fn edit_log_a_refused_pre_call_runs_the_failure_hook_once_and_logs_nothing_else() {
    let upstream = serve_each(vec![reply("200 OK", &HEADERS, ANSWER)]).unwrap();
    let fixture = edit_fixture(upstream.address);
    fixture
        .edit
        .set_mutation(Mutation::Fail(PreCallFailure::Http {
            status: 403,
            detail: JsonValue::String(String::from("forbidden")),
        }));
    let hooks = Arc::new(RecordingProxyHooks::default());
    install_hooks_service(
        &fixture.server.shared.proxy_logging,
        Arc::<RecordingProxyHooks>::clone(&hooks),
    );
    let served = Arc::new(Served::default());
    record_successes(&fixture.server, &served);
    let answered = answer(fixture.router.clone().oneshot(art_edit()).await.unwrap()).await;
    assert_eq!(answered.status, 403, "{:?}", answered.body);
    drain_tasks(&fixture.server).await;
    assert_eq!(hooks.handed_failures().len(), 1);
    assert!(served.successes.lock().unwrap().is_empty());
}

// a post_call guardrail is active, so the success log waits for the post-success hook
async fn guarded_fixture() -> (Fixture, Arc<Served>, Arc<RecordingProxyHooks>) {
    let upstream = serve_each(vec![reply("200 OK", &HEADERS, ANSWER)]).unwrap();
    let fixture = edit_fixture(upstream.address);
    guard_post_call(&fixture.server.shared.proxy_logging, true);
    let hooks = Arc::new(RecordingProxyHooks::default());
    install_hooks_service(
        &fixture.server.shared.proxy_logging,
        Arc::<RecordingProxyHooks>::clone(&hooks),
    );
    let served = Arc::new(Served::default());
    record_successes(&fixture.server, &served);
    let registered = fixture.server.shared.callbacks.write().unwrap().register(
        CallbackIdentity {
            class_name: "Served".to_owned(),
            attributes: IndexMap::new(),
        },
        CallbackSink::Logger(Arc::<Served>::clone(&served)),
        CallbackList::Failure,
    );
    assert_eq!(registered, Registration::Registered);
    (fixture, served, hooks)
}

#[tokio::test]
async fn edit_log_a_guarded_edit_logs_its_success_only_after_the_hook_accepts() {
    let (fixture, served, _hooks) = guarded_fixture().await;
    let held = Arc::new(Held {
        entered: Notify::new(),
        release: Notify::new(),
    });
    fixture
        .hooks
        .set_behavior(HookBehavior::Hold(Arc::clone(&held)));
    let request = fixture.router.clone().oneshot(art_edit());
    let watcher = async {
        held.entered.notified().await;
        drain_tasks(&fixture.server).await;
        let waiting = served.successes.lock().unwrap().len();
        held.release.notify_one();
        waiting
    };
    let (response, waiting) = tokio::join!(request, watcher);
    let answered = answer(response.unwrap()).await;
    assert_eq!(answered.status, 200, "{:?}", answered.body);
    assert_eq!(waiting, 0);
    drain_tasks(&fixture.server).await;
    let logged = served.successes.lock().unwrap();
    assert_eq!(logged.len(), 1);
    assert_eq!(logged[0].call_id.as_deref(), Some(CALL_ID));
    let shown = serde_json::to_value(&logged[0].response).unwrap();
    assert!(shown.get("_hidden_params").is_some(), "{shown}");
}

#[tokio::test]
async fn edit_log_a_guarded_edit_the_hook_refuses_logs_no_success_and_reaches_the_failure_hook() {
    let (fixture, served, hooks) = guarded_fixture().await;
    fixture.hooks.set_behavior(HookBehavior::FailPostSuccess);
    let answered = answer(fixture.router.clone().oneshot(art_edit()).await.unwrap()).await;
    assert_eq!(answered.status, 500, "{:?}", answered.body);
    drain_tasks(&fixture.server).await;
    assert!(served.successes.lock().unwrap().is_empty());
    assert_eq!(served.failures.lock().unwrap().len(), 1);
    assert_eq!(hooks.handed_failures().len(), 1);
}
