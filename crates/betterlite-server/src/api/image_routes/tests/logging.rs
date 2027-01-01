use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use axum::Extension;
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
use chrono::DateTime;
use indexmap::IndexMap;
use rstest::rstest;
use tokio::sync::Notify;
use tokio::time::timeout;
use tower::ServiceExt as _;

use super::{
    ANSWER, Answer, Fixture, Held, HookBehavior, Mutation, answer, edit_request, executor,
    header_of, load, mount,
};
use crate::app::inference::success_logging::tests::guarded::guard_post_call;
use crate::app::inference::success_logging::tests::recording::record_successes;
use crate::guardrails::callback_caps::errors::HttpException;
use crate::pre_call::failure::PreCallFailure;
use crate::proxy_logging::state::callbacks::install_hooks_service;
use crate::proxy_logging::testing::RecordingProxyHooks;
use crate::routes::chat::call_hooks::tests::drain_tasks;
use crate::routes::tests::executor_and_shared;
use crate::state::ServerState;

const HEADERS: [(&str, &str); 1] = [("content-type", "application/json")];
const CALL_ID: &str = "edit-call";
const FAILED: &str = r#"{"error":{"message":"provider failed","type":"server_error"}}"#;
const OPENAI: &str =
    "model: openai/gpt-image-1, api_base: 'http://{address}/v1', api_key: sk-upstream";
// Azure's edit runs through llm_http_handler's async_image_edit_handler, which logs pre_call on a state of its own
const AZURE: &str = "model: azure/my-edits, api_base: 'http://{address}', api_key: azure-key, api_version: '2024-02-01'";
const AZURE_PATH: &str = "/openai/deployments/my-edits/images/edits?api-version=2024-02-01";

// what each success or failure event carries
struct Logged {
    call_id: Option<String>,
    model_id: Option<String>,
    response: Option<Json>,
    api_base: String,
    provider: Option<String>,
}

impl From<&LoggerEvent> for Logged {
    fn from(event: &LoggerEvent) -> Self {
        let payload = &event.payload;
        Self {
            call_id: payload.litellm_call_id.clone(),
            model_id: payload.model_id.clone(),
            response: payload.response.clone(),
            api_base: payload.api_base.clone(),
            provider: payload.custom_llm_provider.clone(),
        }
    }
}

#[derive(Default)]
struct Served {
    successes: Mutex<Vec<Logged>>,
    failures: Mutex<Vec<Logged>>,
}

impl Served {
    fn failed_ids(&self) -> Vec<Option<String>> {
        let failed = self.failures.lock().unwrap_or_else(PoisonError::into_inner);
        failed.iter().map(|event| event.call_id.clone()).collect()
    }
}

#[async_trait]
impl CallbackLogger for Served {
    fn callback_name(&self) -> &'static str {
        "served_edits"
    }

    async fn async_log_success_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        let mut logged = self
            .successes
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        logged.push(Logged::from(&*event));
        Ok(())
    }

    async fn async_log_failure_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        let mut logged = self.failures.lock().unwrap_or_else(PoisonError::into_inner);
        logged.push(Logged::from(&*event));
        Ok(())
    }
}

// the failure callback's HTTPException replaces the refusal, and ProxyException writes the type its status stands for
fn assert_replaced(answered: &Answer) {
    assert_eq!(answered.status, 418, "{:?}", answered.body);
    let error = &answered.body.as_ref().unwrap()["error"];
    assert_eq!(error.get("message"), Some(&JsonValue::from("replaced")));
    let error_type = error.get("type");
    assert_eq!(error_type, Some(&JsonValue::from("invalid_request_error")));
    assert_eq!(error.get("param"), Some(&JsonValue::Null));
    assert_eq!(error.get("code"), Some(&JsonValue::from("418")));
}

fn routed_fixture(address: SocketAddr, deployment: &str) -> Fixture {
    let listed = deployment.replace("{address}", &address.to_string());
    let config = load(&format!(
        "model_list:
  - model_name: art
    model_info: {{id: edited}}
    litellm_params: {{{listed}}}
router_settings: {{num_retries: 0}}"
    ));
    Fixture::new(&config, executor(&config))
}

fn edit_fixture(address: SocketAddr) -> Fixture {
    routed_fixture(address, OPENAI)
}

// a recording success and failure logger in the server's own logging wiring and registry
fn record_both(state: &Arc<ServerState>) -> Arc<Served> {
    let recorder = Arc::new(Served::default());
    record_successes(state, &recorder);
    let registered = state.shared.callbacks.write().unwrap().register(
        CallbackIdentity {
            class_name: "Served".to_owned(),
            attributes: IndexMap::new(),
        },
        CallbackSink::Logger(Arc::<Served>::clone(&recorder)),
        CallbackList::Failure,
    );
    assert_eq!(registered, Registration::Registered);
    recorder
}

fn recording_hooks(state: &ServerState) -> Arc<RecordingProxyHooks> {
    let hooks = Arc::new(RecordingProxyHooks::default());
    install_hooks_service(
        &state.shared.proxy_logging,
        Arc::<RecordingProxyHooks>::clone(&hooks),
    );
    hooks
}

// no model_list and no router, so the CLI model sends the edit to litellm.aimage_edit over the key and base in the state's environment
fn direct_fixture(
    address: SocketAddr,
    model: &str,
) -> (Fixture, Arc<Served>, Arc<RecordingProxyHooks>) {
    let mut fixture = edit_fixture(address);
    let environment = BTreeMap::from([
        (
            String::from("OPENAI_API_KEY"),
            String::from("sk-environment"),
        ),
        (
            String::from("OPENAI_API_BASE"),
            format!("http://{address}/v1"),
        ),
    ]);
    let config = load("router_settings: {num_retries: 0}");
    let (chat, mut shared) = executor_and_shared(&config, environment, None);
    shared.cli.user_model = Some(model.to_owned());
    let direct = Arc::new(ServerState::new(&config, Arc::new(chat), Arc::new(shared)));
    assert!(direct.shared.router.get().is_none());
    fixture.router = mount(Arc::clone(&fixture.state)).layer(Extension(Arc::clone(&direct)));
    let recorder = record_both(&direct);
    let hooks = recording_hooks(&direct);
    fixture.server = direct;
    (fixture, recorder, hooks)
}

fn edit_for(model: &str) -> Request<Body> {
    let mut request = edit_request(
        "/images/edits",
        &[
            ("model", None, model),
            ("prompt", None, "paint"),
            ("user", None, "painter"),
            ("size", None, "1024x1024"),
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
    let request = edit_for("art");
    let answered = answer(fixture.router.clone().oneshot(request).await.unwrap()).await;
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
    let hooks = recording_hooks(&fixture.server);
    let served = record_both(&fixture.server);
    let request = edit_for("art");
    let answered = answer(fixture.router.clone().oneshot(request).await.unwrap()).await;
    assert_eq!(answered.status, 500, "{:?}", answered.body);
    drain_tasks(&fixture.server).await;
    assert_eq!(served.failed_ids(), [Some(CALL_ID.to_owned())]);
    assert_eq!(hooks.handed_failures().len(), 1);
    let handed = hooks.failure_logging();
    assert_eq!(handed.len(), 1);
    let stored = handed[0].details().standard_logging_object.unwrap();
    assert_eq!(stored["litellm_call_id"].as_str(), Some(CALL_ID));
    assert!(served.successes.lock().unwrap().is_empty());
}

// with no x-litellm-call-id the pre-call step mints the request's id, and the failure answers with the logged one
#[tokio::test]
async fn edit_log_a_failed_edit_without_a_call_id_header_answers_the_logged_id() {
    let upstream = serve_each(vec![reply("500 Failed", &HEADERS, FAILED)]).unwrap();
    let fixture = edit_fixture(upstream.address);
    let served = record_both(&fixture.server);
    let mut request = edit_for("art");
    request.headers_mut().remove("x-litellm-call-id");
    let answered = answer(fixture.router.clone().oneshot(request).await.unwrap()).await;
    assert_eq!(answered.status, 500, "{:?}", answered.body);
    drain_tasks(&fixture.server).await;
    let answered_id = header_of(&answered.headers, "x-litellm-call-id");
    assert!(answered_id.is_some());
    assert_eq!(served.failed_ids(), [answered_id]);
}

#[tokio::test]
async fn edit_log_a_refused_pre_call_runs_the_failure_hook_once_and_logs_nothing_else() {
    let upstream = serve_each(vec![reply("200 OK", &HEADERS, ANSWER)]).unwrap();
    let fixture = edit_fixture(upstream.address);
    fixture.edit.set_mutation(Mutation::Refuse(
        PreCallFailure::Http {
            status: 403,
            detail: JsonValue::String(String::from("forbidden")),
        },
        String::from("refusal-call"),
    ));
    let hooks = recording_hooks(&fixture.server);
    hooks.set_failure(Some(HttpException {
        status: 418,
        detail: String::from("replaced"),
    }));
    let served = record_both(&fixture.server);
    let request = edit_for("art");
    let answered = answer(fixture.router.clone().oneshot(request).await.unwrap()).await;
    assert_replaced(&answered);
    // no logging object exists yet, so the id the refused data carries answers, not the intake header's
    let answered_id = header_of(&answered.headers, "x-litellm-call-id");
    assert_eq!(answered_id.as_deref(), Some("refusal-call"));
    drain_tasks(&fixture.server).await;
    assert_eq!(hooks.handed_failures().len(), 1);
    // the refusal comes before the route shares its logging object, so the hook gets none
    assert!(hooks.failure_logging().is_empty());
    assert!(served.successes.lock().unwrap().is_empty());
}

// the data's id differs from the logging object's, and request_litellm_call_id takes the object's first
#[tokio::test]
async fn edit_log_a_failed_edit_answers_the_logging_object_id_over_the_data_id() {
    let upstream = serve_each(vec![reply("500 Failed", &HEADERS, FAILED)]).unwrap();
    let fixture = edit_fixture(upstream.address);
    let served = record_both(&fixture.server);
    let data_id = String::from("data-call");
    fixture.edit.set_mutation(Mutation::SetCallId(data_id));
    let answered = answer(
        fixture
            .router
            .clone()
            .oneshot(edit_for("art"))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(answered.status, 500, "{:?}", answered.body);
    let answered_id = header_of(&answered.headers, "x-litellm-call-id");
    assert_eq!(answered_id.as_deref(), Some(CALL_ID));
    drain_tasks(&fixture.server).await;
    assert_eq!(served.failed_ids(), [Some(CALL_ID.to_owned())]);
}

// a pre-call step that rewrites litellm_call_id leaves its id in the call's litellm_params, while the object keeps the intake id for the payload
#[tokio::test]
async fn edit_log_a_served_edit_logs_the_data_id_in_the_call_params_and_the_object_id_elsewhere() {
    let upstream = serve_each(vec![reply("200 OK", &HEADERS, ANSWER)]).unwrap();
    let fixture = edit_fixture(upstream.address);
    let served = Arc::new(Served::default());
    record_successes(&fixture.server, &served);
    let data_id = String::from("data-call");
    fixture.edit.set_mutation(Mutation::SetCallId(data_id));
    let answered = answer(
        fixture
            .router
            .clone()
            .oneshot(edit_for("art"))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(answered.status, 200, "{:?}", answered.body);
    drain_tasks(&fixture.server).await;
    let logged = served.successes.lock().unwrap();
    assert_eq!(logged.len(), 1);
    assert_eq!(logged[0].call_id.as_deref(), Some(CALL_ID));
    let state = fixture.hooks.logging.lock().unwrap().take().unwrap();
    let held = state.lock().unwrap();
    assert_eq!(held.litellm_call_id, CALL_ID);
    let details = &held.model_call_details;
    let Some(Json::Object(call_params)) = details.get("litellm_params") else {
        panic!("image_edit wrote the call's litellm_params: {details:?}");
    };
    let nested = Json::Text(String::from("data-call"));
    assert_eq!(call_params.get("litellm_call_id"), Some(&nested));
}

// OpenRouter's defaults drop model_info from the edit options, and the update still keeps the router's deployment, so the failure listener counts it
#[tokio::test]
async fn edit_log_a_failed_openrouter_edit_keeps_the_deployment_id_for_the_failure_count() {
    let upstream = serve_each(vec![reply("500 Failed", &HEADERS, FAILED)]).unwrap();
    let deployment = "model: openrouter/google/primary, api_base: 'http://{address}', api_key: first, additional_drop_params: [user]";
    let fixture = routed_fixture(upstream.address, deployment);
    let served = record_both(&fixture.server);
    let answered = answer(
        fixture
            .router
            .clone()
            .oneshot(edit_for("art"))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(answered.status, 500, "{:?}", answered.body);
    drain_tasks(&fixture.server).await;
    let failed = served.failures.lock().unwrap();
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].model_id.as_deref(), Some("edited"));
    let cooldowns = &fixture.server.token_limits.as_ref().unwrap().cooldowns;
    assert_eq!(cooldowns.counters.failures_for_minute("edited"), 1);
    assert_eq!(upstream.finish().unwrap().len(), 1);
}

// the router hands aimage_edit the request's object, so the resolved options, the request's id and the provider's pre_call land on it
#[rstest]
#[case::openai(OPENAI, "openai", "/v1/images/edits")]
#[case::azure(AZURE, "azure", AZURE_PATH)]
#[tokio::test]
async fn edit_log_a_routed_edit_writes_the_provider_call_on_the_request_object(
    #[case] deployment: &str,
    #[case] provider: &str,
    #[case] path: &str,
) {
    let upstream = serve_each(vec![reply("200 OK", &HEADERS, ANSWER)]).unwrap();
    let fixture = routed_fixture(upstream.address, deployment);
    let served = Arc::new(Served::default());
    record_successes(&fixture.server, &served);
    let answered = answer(
        fixture
            .router
            .clone()
            .oneshot(edit_for("art"))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(answered.status, 200, "{:?}", answered.body);
    drain_tasks(&fixture.server).await;
    let url = format!("http://{}{path}", upstream.address);
    let logged = served.successes.lock().unwrap();
    assert_eq!(logged.len(), 1);
    assert_eq!(logged[0].api_base, url);
    assert_eq!(logged[0].provider.as_deref(), Some(provider));
    assert_eq!(logged[0].call_id.as_deref(), Some(CALL_ID));
    assert_eq!(logged[0].model_id.as_deref(), Some("edited"));
    let state = fixture.hooks.logging.lock().unwrap().take().unwrap();
    let held = state.lock().unwrap();
    let size = Json::Text(String::from("1024x1024"));
    assert_eq!(held.optional_params.get("size"), Some(&size));
    assert_eq!(held.litellm_params.get("api_base"), Some(&Json::Text(url)));
    let details = &held.model_call_details;
    let Some(Json::Object(options)) = details.get("optional_params") else {
        panic!("image_edit wrote the call's optional_params: {details:?}");
    };
    assert_eq!(options.get("size"), Some(&size));
    assert_eq!(
        details.get("input"),
        Some(&Json::Text(String::from("paint")))
    );
    let Some(Json::Object(call_params)) = details.get("litellm_params") else {
        panic!("image_edit wrote the call's litellm_params: {details:?}");
    };
    let call_id = Json::Text(CALL_ID.to_owned());
    assert_eq!(call_params.get("litellm_call_id"), Some(&call_id));
    assert_eq!(held.litellm_params.get("litellm_call_id"), Some(&call_id));
    let Some(Json::Text(started)) = details.get("api_call_start_time") else {
        panic!("pre_call stamped the provider call: {details:?}");
    };
    DateTime::parse_from_rfc3339(started).unwrap();
}

// a failed provider call leaves the same details on the object the failure hook and the failure logger read
#[rstest]
#[case::openai(OPENAI, "openai", "/v1/images/edits")]
#[case::azure(AZURE, "azure", AZURE_PATH)]
#[tokio::test]
async fn edit_log_a_failed_routed_edit_logs_the_provider_call_on_the_request_object(
    #[case] deployment: &str,
    #[case] provider: &str,
    #[case] path: &str,
) {
    let upstream = serve_each(vec![reply("500 Failed", &HEADERS, FAILED)]).unwrap();
    let fixture = routed_fixture(upstream.address, deployment);
    let hooks = recording_hooks(&fixture.server);
    let served = record_both(&fixture.server);
    let answered = answer(
        fixture
            .router
            .clone()
            .oneshot(edit_for("art"))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(answered.status, 500, "{:?}", answered.body);
    drain_tasks(&fixture.server).await;
    let url = format!("http://{}{path}", upstream.address);
    let failed = served.failures.lock().unwrap();
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].api_base, url);
    assert_eq!(failed[0].provider.as_deref(), Some(provider));
    assert_eq!(failed[0].call_id.as_deref(), Some(CALL_ID));
    let handed = hooks.failure_logging();
    assert_eq!(handed.len(), 1);
    let details = handed[0].details();
    let params = details.optional_params.unwrap();
    assert_eq!(params.get("size"), Some(&JsonValue::from("1024x1024")));
    let Some(JsonValue::String(started)) = details.first_api_call_start_time else {
        panic!("pre_call stamped the provider call");
    };
    DateTime::parse_from_rfc3339(&started).unwrap();
    let stored = details.standard_logging_object.unwrap();
    assert_eq!(stored["api_base"].as_str(), Some(url.as_str()));
}

// a post_call guardrail is active, so the success log waits for the post-success hook
async fn guarded_fixture() -> (Fixture, Arc<Served>, Arc<RecordingProxyHooks>) {
    let upstream = serve_each(vec![reply("200 OK", &HEADERS, ANSWER)]).unwrap();
    let fixture = edit_fixture(upstream.address);
    guard_post_call(&fixture.server.shared.proxy_logging, true);
    let hooks = recording_hooks(&fixture.server);
    let served = record_both(&fixture.server);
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
    let request = fixture.router.clone().oneshot(edit_for("art"));
    let watcher = async {
        held.entered.notified().await;
        drain_tasks(&fixture.server).await;
        let waiting = served.successes.lock().unwrap().len();
        held.release.notify_one();
        waiting
    };
    let joined = async { tokio::join!(request, watcher) };
    let (response, waiting) = timeout(Duration::from_secs(30), joined).await.unwrap();
    let answered = answer(response.unwrap()).await;
    assert_eq!(answered.status, 200, "{:?}", answered.body);
    assert_eq!(
        answered.body.as_ref().unwrap()["mutated"],
        JsonValue::Bool(true)
    );
    assert_eq!(waiting, 0);
    drain_tasks(&fixture.server).await;
    let logged = served.successes.lock().unwrap();
    assert_eq!(logged.len(), 1);
    assert_eq!(logged[0].call_id.as_deref(), Some(CALL_ID));
    let shown = serde_json::to_value(&logged[0].response).unwrap();
    assert_eq!(
        shown["data"][0]["b64_json"],
        JsonValue::from("YQ=="),
        "{shown}"
    );
    assert_eq!(
        shown["_hidden_params"]["model_id"],
        JsonValue::from("edited"),
        "{shown}"
    );
    assert!(shown.get("mutated").is_none(), "{shown}");
}

#[tokio::test]
async fn edit_log_a_guarded_edit_the_hook_refuses_logs_no_success_and_reaches_the_failure_hook() {
    let (fixture, served, hooks) = guarded_fixture().await;
    fixture.hooks.set_behavior(HookBehavior::FailPostSuccess);
    hooks.set_failure(Some(HttpException {
        status: 418,
        detail: String::from("replaced"),
    }));
    let request = edit_for("art");
    let answered = answer(fixture.router.clone().oneshot(request).await.unwrap()).await;
    assert_replaced(&answered);
    drain_tasks(&fixture.server).await;
    assert!(served.successes.lock().unwrap().is_empty());
    let refusals = hooks.handed_failures();
    assert_eq!(refusals.len(), 1);
    let refusal = refusals[0].error.to_string();
    assert!(
        refusal.contains("the post success hook refused"),
        "{refusal}"
    );
    let handed = hooks.failure_logging();
    assert_eq!(handed.len(), 1);
    // a mark written on the state the post-success hook saw shows through the failure hook's object, so both are one state
    let seen = fixture.hooks.logging.lock().unwrap().take().unwrap();
    seen.lock().unwrap().model_call_details.insert(
        String::from("model"),
        Json::Text(String::from("refused-mark")),
    );
    assert_eq!(handed[0].details().model.as_deref(), Some("refused-mark"));
}

#[tokio::test]
async fn edit_log_a_direct_edit_logs_its_success_once_with_the_pre_call_id() {
    let upstream = serve_each(vec![reply("200 OK", &HEADERS, ANSWER)]).unwrap();
    let (fixture, served, _hooks) = direct_fixture(upstream.address, "openai/gpt-image-1");
    let request = edit_for("openai/gpt-image-1");
    let answered = answer(fixture.router.clone().oneshot(request).await.unwrap()).await;
    assert_eq!(answered.status, 200, "{:?}", answered.body);
    drain_tasks(&fixture.server).await;
    let logged = served.successes.lock().unwrap();
    assert_eq!(logged.len(), 1);
    assert_eq!(logged[0].call_id.as_deref(), Some(CALL_ID));
    // image_edit's update and the handler's pre_call land on the request's object: the resolved provider and the complete URL
    assert_eq!(logged[0].provider.as_deref(), Some("openai"));
    let url = format!("http://{}/v1/images/edits", upstream.address);
    assert_eq!(logged[0].api_base, url);
    assert!(served.failed_ids().is_empty());
    let sent = upstream.finish().unwrap();
    assert!(
        sent[0]
            .head
            .to_lowercase()
            .contains("bearer sk-environment")
    );
    // the edit's own stamp keeps the caller's user, where the chat stamp would clear it
    let state = fixture.hooks.logging.lock().unwrap().take().unwrap();
    assert_eq!(state.lock().unwrap().user.as_deref(), Some("painter"));
}

#[tokio::test]
async fn edit_log_a_failed_direct_edit_logs_one_failure_and_runs_the_failure_hook_once() {
    let upstream = serve_each(vec![reply("500 Failed", &HEADERS, FAILED)]).unwrap();
    let (fixture, served, hooks) = direct_fixture(upstream.address, "openai/gpt-image-1");
    let request = edit_for("openai/gpt-image-1");
    let answered = answer(fixture.router.clone().oneshot(request).await.unwrap()).await;
    assert_eq!(answered.status, 500, "{:?}", answered.body);
    drain_tasks(&fixture.server).await;
    assert_eq!(served.failed_ids(), [Some(CALL_ID.to_owned())]);
    let failed = served.failures.lock().unwrap();
    assert_eq!(failed[0].provider.as_deref(), Some("openai"));
    let url = format!("http://{}/v1/images/edits", upstream.address);
    assert_eq!(failed[0].api_base, url);
    assert_eq!(hooks.handed_failures().len(), 1);
    assert!(served.successes.lock().unwrap().is_empty());
}

// get_llm_provider raises inside aimage_edit's @client wrapper, so the unresolved model still logs on the passed object
#[tokio::test]
async fn edit_log_a_direct_edit_with_no_provider_logs_one_failure_and_calls_nothing() {
    let upstream = serve_each(Vec::new()).unwrap();
    let (fixture, served, hooks) = direct_fixture(upstream.address, "unmapped-edit-model");
    let request = edit_for("unmapped-edit-model");
    let answered = answer(fixture.router.clone().oneshot(request).await.unwrap()).await;
    assert_eq!(answered.status, 400, "{:?}", answered.body);
    drain_tasks(&fixture.server).await;
    assert_eq!(served.failed_ids(), [Some(CALL_ID.to_owned())]);
    assert_eq!(hooks.handed_failures().len(), 1);
    assert!(upstream.finish().unwrap().is_empty());
}
