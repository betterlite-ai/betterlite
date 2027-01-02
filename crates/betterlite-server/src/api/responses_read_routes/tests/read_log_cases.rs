#![cfg(test)]

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;

use axum::http::Method;
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_destination::model::ModelDefaults;
use betterlite_core::api::response_id_codecs::response::build_response_id;
use betterlite_core::api::responses_id_security::error::ResponsesIdSecurityError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve_each;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::{LoggerEvent, SuccessCall};
use betterlite_logging::fields::payload::records::ErrorInformation;
use betterlite_logging::fields::status::LoggingStatus;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::registry::Registration;
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_logging::registry::sink::CallbackSink;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_server_base::auth_context::testing::caller_through_key_stage;
use chrono::DateTime;
use futures_util::FutureExt as _;
use indexmap::IndexMap;
use rstest::rstest;
use tokio::time::timeout;

use super::failure_cases::FailingPreCall;
use super::harness::{
    Answer, CANCEL_BODY, DELETE_BODY, GET_BODY, ITEMS_BODY, PROVIDER_BUSY, config, error_member,
    exchange, master_config, no_cache_store, polling_router, provider_request, read_state,
    routed_state, router_for, send,
};
use super::hook_cases::CallDetailsLogger;
use super::router_cases::{by_id_router, by_id_server};
use crate::api::llm_api_exception::LlmApiFailure;
use crate::api::responses_read_routes::processor::{
    ProviderOperation, ProviderOutcome, ResponsesProcessor, ServerProcessor,
};
use crate::app::inference::success_logging::tests::recording::record_successes;
use crate::auth::auth_key_lookup::tests::master_caller;
use crate::guardrails::callback_caps::errors::HttpException;
use crate::pre_call::failure::{PreCallError, PreCallFailure};
use crate::proxy_logging::state::callbacks::install_hooks_service;
use crate::proxy_logging::testing::RecordingProxyHooks;
use crate::routes::chat::call_hooks::tests::drain_tasks;
use crate::routes::tests::state_for;
use crate::state::ServerState;

const JSON: [(&str, &str); 1] = [("content-type", "application/json")];
const CALLER_METADATA: &str = r#"{"metadata":{"tag":"caller"}}"#;

type Shared = Arc<Mutex<LoggingState>>;

// the request's callback logger for both outcomes and the proxy callback's failure hook
struct Logs {
    seen: Arc<Seen>,
    hooks: Arc<RecordingProxyHooks>,
}

#[derive(Clone)]
struct Event {
    kind: &'static str,
    call_id: Option<String>,
    metadata: IndexMap<String, Json>,
    response: Option<Json>,
    api_base: String,
    status: LoggingStatus,
    error_str: Option<String>,
    error_information: Option<ErrorInformation>,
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
            response: event.payload.response.clone(),
            api_base: event.payload.api_base.clone(),
            status: event.payload.status,
            error_str: event.payload.error_str.clone(),
            error_information: event.payload.error_information.clone(),
        });
    }

    fn of(&self, kind: &str) -> Vec<Event> {
        let events = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        events
            .iter()
            .filter(|event| event.kind == kind)
            .cloned()
            .collect()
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

// ServerProcessor behind a recorder of the request state the handler shares with it
struct Capturing {
    inner: ServerProcessor,
    states: Mutex<Vec<Shared>>,
}

impl Capturing {
    fn over(server: &Arc<ServerState>) -> Arc<Self> {
        Arc::new(Self {
            inner: ServerProcessor {
                state: Arc::clone(server),
            },
            states: Mutex::default(),
        })
    }

    fn only(&self) -> Shared {
        let states = self.states.lock().unwrap_or_else(PoisonError::into_inner);
        assert_eq!(states.len(), 1, "one request state per read");
        Arc::clone(&states[0])
    }
}

#[async_trait]
impl ResponsesProcessor for Capturing {
    async fn invoke(
        &self,
        operation: ProviderOperation,
        data: JsonMap,
        auth: &UserAPIKeyAuth,
        logging: &Shared,
    ) -> Result<ProviderOutcome, LlmApiFailure> {
        let outcome = self.inner.invoke(operation, data, auth, logging).await;
        self.states
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Arc::clone(logging));
        outcome
    }

    async fn rejected(&self, error: PreCallError, auth: &UserAPIKeyAuth) -> Response {
        self.inner.rejected(error, auth).await
    }

    async fn denied(
        &self,
        error: ResponsesIdSecurityError,
        data: JsonMap,
        auth: &UserAPIKeyAuth,
        logging: Shared,
    ) -> Response {
        {
            let mut states = self.states.lock().unwrap_or_else(PoisonError::into_inner);
            assert!(
                states.is_empty(),
                "a denied read never reached the provider"
            );
            states.push(Arc::clone(&logging));
        }
        self.inner.denied(error, data, auth, logging).await
    }
}

fn record(server: &Arc<ServerState>) -> Logs {
    let seen = Arc::new(Seen::default());
    record_successes(server, &seen);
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
        CallbackSink::Logger(Arc::<Seen>::clone(&seen)),
        CallbackList::Failure,
    );
    assert_eq!(registered, Registration::Registered);
    Logs { seen, hooks }
}

// what one by-id read answered, what the loggers saw, the request's state and the served deployment's base
struct ReadRun {
    answer: Answer,
    logs: Logs,
    state: Shared,
    base: String,
}

async fn read(method: Method, suffix: &str, body: &str, upstream: (u16, &str)) -> ReadRun {
    let (second, encoded, server) = by_id_server().await;
    let logs = record(&server);
    let capturing = Capturing::over(&server);
    let router = by_id_router(&server, Arc::<Capturing>::clone(&capturing));
    let path = format!("/v1/responses/{encoded}{suffix}");
    let request = provider_request(method, &path, body, &master_caller(), "read-call");
    let (status, reply) = upstream;
    let (answer, _call) = exchange(&router, request, &second, status, reply).await;
    drain_tasks(&server).await;
    let base = format!("http://{}/v1", second.local_addr().unwrap());
    ReadRun {
        answer,
        logs,
        state: capturing.only(),
        base,
    }
}

fn text(value: &str) -> Json {
    Json::Text(value.to_owned())
}

// the value under a path of nested objects, in the state's litellm_params or a callback's metadata
fn nested<'params>(
    params: &'params IndexMap<String, Json>,
    path: &[&str],
) -> Option<&'params Json> {
    let (first, rest) = path.split_first()?;
    let mut found = params.get(*first)?;
    for name in rest {
        let Json::Object(fields) = found else {
            return None;
        };
        found = fields.get(*name)?;
    }
    Some(found)
}

// the router's model_group is the decoded deployment id; _update_kwargs_with_deployment writes the deployment, its model_info and the configured name beside it
fn assert_router_metadata(
    metadata: &IndexMap<String, Json>,
    id: &str,
    (name, model): (&str, &str),
) {
    assert_eq!(metadata.get("model_group"), Some(&text(id)));
    assert_eq!(metadata.get("deployment_model_name"), Some(&text(name)));
    assert_eq!(metadata.get("deployment"), Some(&text(model)));
    assert_eq!(nested(metadata, &["model_info", "id"]), Some(&text(id)));
}

// the read functions write the router's copy into the metadata only, never a top-level model_info
fn assert_routed_state(params: &IndexMap<String, Json>, deployment: &str) {
    let routed = ["litellm_metadata", "model_info", "id"];
    assert_eq!(nested(params, &routed), Some(&text(deployment)));
    assert!(!params.contains_key("model_info"));
}

// the one call a call-details logger got for a by-id read the second deployment served
async fn logged_call(method: Method, suffix: &str, body: &str) -> Arc<SuccessCall> {
    let (second, encoded, server) = by_id_server().await;
    let details = Arc::new(CallDetailsLogger::default());
    record_successes(&server, &details);
    let router = by_id_router(&server, Capturing::over(&server));
    let path = format!("/v1/responses/{encoded}{suffix}");
    let request = provider_request(method, &path, "{}", &master_caller(), "read-call");
    let (answer, _call) = exchange(&router, request, &second, 200, body).await;
    assert_eq!(answer.status, 200);
    drain_tasks(&server).await;
    let calls = details.calls.lock().unwrap();
    let [Some(call)] = calls.as_slice() else {
        panic!("the success log ran {} times", calls.len());
    };
    Arc::clone(call)
}

#[derive(Clone, Copy)]
enum Shown {
    // aget_responses re-encodes the id with the deployment that served it
    Encoded(&'static str),
    // acancel_responses returns the provider's id unchanged
    Plain(&'static str),
    // a DeleteResponseResult gets no standard payload
    Nothing,
}

#[rstest]
#[case::get(Method::GET, "", GET_BODY, Shown::Encoded("resp_ok"))]
#[case::cancel(Method::POST, "/cancel", CANCEL_BODY, Shown::Plain("resp_cancelled"))]
#[case::delete(Method::DELETE, "", DELETE_BODY, Shown::Nothing)]
#[tokio::test]
async fn read_log_a_served_read_logs_one_success(
    #[case] method: Method,
    #[case] suffix: &str,
    #[case] body: &str,
    #[case] shown: Shown,
) {
    let call = logged_call(method.clone(), suffix, body).await;
    let run = read(method, suffix, "{}", (200, body)).await;
    assert_eq!(run.answer.status, 200);
    let logged = run.logs.seen.of("success");
    assert_eq!(logged.len(), 1);
    assert_eq!(logged[0].call_id.as_deref(), Some("read-call"));
    let second = ("second-group", "openai/second-model");
    assert_router_metadata(&logged[0].metadata, "dep-b", second);
    assert!(run.logs.seen.of("failure").is_empty());
    // the logger reads the isolated copy the success log built its payload on, not the state the route keeps for its headers
    let stored = call.call_details.get("standard_logging_object");
    // the GET logs the complete Responses base and the cancel its suffixed URL
    let expected = match shown {
        Shown::Encoded(id) => Some((
            build_response_id(Some("openai"), Some("dep-b"), id),
            "/responses",
        )),
        Shown::Plain(id) => Some((id.to_owned(), "/responses/resp_upstream/cancel")),
        Shown::Nothing => None,
    };
    let Some((id, path)) = expected else {
        assert!(stored.is_none(), "a delete builds no standard payload");
        return;
    };
    let Some(Json::Object(payload)) = stored else {
        panic!("no standard payload on the call details: {stored:?}");
    };
    assert_eq!(payload.get("litellm_call_id"), Some(&text("read-call")));
    assert_eq!(payload.get("status"), Some(&text("success")));
    assert_eq!(logged[0].api_base, format!("{}{path}", run.base));
    let response = serde_json::to_value(&logged[0].response).unwrap();
    assert_eq!(response["id"], JsonValue::String(id));
    assert_eq!(
        response["model"],
        JsonValue::String("gpt-4o-mini".to_owned())
    );
}

#[tokio::test]
async fn read_log_an_input_items_read_logs_the_answered_page() {
    let run = read(Method::GET, "/input_items", "{}", (200, ITEMS_BODY)).await;
    assert_eq!(run.answer.status, 200);
    let logged = run.logs.seen.of("success");
    assert_eq!(logged.len(), 1);
    assert_eq!(logged[0].call_id.as_deref(), Some("read-call"));
    let page = serde_json::to_value(&logged[0].response).unwrap();
    assert_eq!(page["object"], JsonValue::String("list".to_owned()));
    assert_eq!(
        page["data"][0]["id"],
        JsonValue::String("item_1".to_owned())
    );
    assert!(run.logs.seen.of("failure").is_empty());
}

// one deployment whose first attempt answers 500 and whose retry serves the body, read under one call id
async fn retried(method: Method, served: &str) -> ReadRun {
    let busy = reply("500 Internal Server Error", &JSON, PROVIDER_BUSY);
    let upstream = serve_each(vec![busy, reply("200 OK", &JSON, served)]).unwrap();
    let base = format!("http://{}/v1", upstream.address);
    let yaml = format!(
        "model_list:\n  - model_name: only-group\n    litellm_params: {{model: openai/only-model, api_base: '{base}', api_key: sk-only}}\n    model_info: {{id: dep-a}}\ngeneral_settings:\n  master_key: sk-master\nrouter_settings:\n  num_retries: 1\n  retry_after: 0\n"
    );
    let server = routed_state(&config(&yaml));
    let logs = record(&server);
    let capturing = Capturing::over(&server);
    let (state, _recorder) = read_state(
        &server,
        ModelDefaults::default(),
        Arc::<Capturing>::clone(&capturing),
        no_cache_store(),
    );
    let encoded = build_response_id(Some("openai"), Some("dep-a"), "resp_upstream");
    let path = format!("/v1/responses/{encoded}");
    let request = provider_request(method, &path, "{}", &master_caller(), "read-call");
    let answer = send(&router_for(state), request).await;
    drain_tasks(&server).await;
    ReadRun {
        answer,
        logs,
        state: capturing.only(),
        base,
    }
}

// the first attempt answers 500 and the retry 200, so the one logging object sees a failure and then the success
#[tokio::test]
async fn read_log_a_retried_get_logs_one_failure_then_one_success_under_one_call_id() {
    let run = retried(Method::GET, GET_BODY).await;
    let (answer, logs, base) = (run.answer, run.logs, run.base);
    assert_eq!(answer.status, 200);
    let events = logs.seen.0.lock().unwrap();
    let order: Vec<&str> = events.iter().map(|event| event.kind).collect();
    assert_eq!(order, ["failure", "success"]);
    let (failure, success) = (&events[0], &events[1]);
    assert_eq!(failure.call_id.as_deref(), Some("read-call"));
    assert_eq!(success.call_id.as_deref(), Some("read-call"));
    let logged_base = format!("{base}/responses");
    assert_eq!(failure.api_base, logged_base);
    assert_eq!(success.api_base, logged_base);
    let only = ("only-group", "openai/only-model");
    assert_router_metadata(&failure.metadata, "dep-a", only);
    assert_router_metadata(&success.metadata, "dep-a", only);
    drop(events);
    assert!(logs.hooks.handed_failures().is_empty());
    let request_state = run.state.lock().unwrap();
    assert_eq!(
        request_state.optional_params.get("response_id"),
        Some(&text("resp_upstream"))
    );
    assert_routed_state(&request_state.litellm_params, "dep-a");
    // each attempt moves api_call_start_time, and the first attempt's time stays the request's first
    let details = &request_state.model_call_details;
    let Some(Json::Text(first)) = details.get("first_api_call_start_time") else {
        panic!("no first_api_call_start_time: {details:?}");
    };
    let Some(Json::Text(retry)) = details.get("api_call_start_time") else {
        panic!("no api_call_start_time: {details:?}");
    };
    let first_at = DateTime::parse_from_rfc3339(first).unwrap();
    let retry_at = DateTime::parse_from_rfc3339(retry).unwrap();
    assert!(first_at < retry_at, "{first} then {retry}");
}

// the retry's own delete result reaches a payload logger as a success, with nothing of the 500 the first attempt stored
#[tokio::test]
async fn read_log_a_retried_delete_logs_its_own_success_payload() {
    let run = retried(Method::DELETE, DELETE_BODY).await;
    assert_eq!(run.answer.status, 200);
    let events = run.logs.seen.0.lock().unwrap();
    let [failure, success] = events.as_slice() else {
        panic!("the loggers saw {} events", events.len());
    };
    assert_eq!(
        (failure.kind, failure.status),
        ("failure", LoggingStatus::Failure)
    );
    assert_eq!(
        (success.kind, success.status),
        ("success", LoggingStatus::Success)
    );
    assert_eq!(failure.call_id.as_deref(), Some("read-call"));
    assert_eq!(success.call_id.as_deref(), Some("read-call"));
    assert!(success.error_str.is_none());
    // a success builds its error information from no exception, so every text is empty and none is the 500's
    let information = success.error_information.as_ref().unwrap();
    let empty = Some(Some(String::new()));
    assert_eq!(information.error_code, empty);
    assert_eq!(information.error_class, empty);
    assert_eq!(information.error_message, empty);
    assert_eq!(information.llm_provider, empty);
    let failed = failure.error_information.as_ref().unwrap();
    assert_ne!(failed.error_code, empty);
    let response = serde_json::to_value(&success.response).unwrap();
    assert_eq!(response["deleted"], JsonValue::Bool(true));
}

#[tokio::test]
async fn read_log_an_upstream_404_logs_one_failure_and_runs_the_hook_once() {
    let run = read(Method::GET, "", "{}", (404, PROVIDER_BUSY)).await;
    assert_eq!(run.answer.status, 404);
    let failed = run.logs.seen.of("failure");
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].call_id.as_deref(), Some("read-call"));
    assert_eq!(failed[0].api_base, format!("{}/responses", run.base));
    assert_eq!(run.logs.hooks.handed_failures().len(), 1);
    let handed = run.logs.hooks.failure_logging();
    assert_eq!(handed.len(), 1);
    let details = handed[0].details();
    let stored = details.standard_logging_object.unwrap();
    assert_eq!(stored["litellm_call_id"].as_str(), Some("read-call"));
    let params = details.optional_params.unwrap();
    assert_eq!(
        params.get("response_id"),
        Some(&JsonValue::String("resp_upstream".to_owned()))
    );
    assert!(run.logs.seen.of("success").is_empty());
    assert_routed_state(&run.state.lock().unwrap().litellm_params, "dep-b");
}

// the server maps the caller's metadata and the router's litellm_metadata into the write call as two buckets
#[rstest]
#[case::delete(Method::DELETE, "", DELETE_BODY)]
#[case::cancel(Method::POST, "/cancel", CANCEL_BODY)]
#[tokio::test]
async fn read_log_a_write_keeps_the_callers_metadata_beside_the_routers(
    #[case] method: Method,
    #[case] suffix: &str,
    #[case] body: &str,
) {
    let run = read(method, suffix, CALLER_METADATA, (200, body)).await;
    assert_eq!(run.answer.status, 200);
    let state = run.state.lock().unwrap();
    let params = &state.litellm_params;
    assert_eq!(nested(params, &["metadata", "tag"]), Some(&text("caller")));
    let group = ["litellm_metadata", "model_group"];
    assert_eq!(nested(params, &group), Some(&text("dep-b")));
    assert_routed_state(params, "dep-b");
}

// the id security hook raises inside async_pre_call_hook, so the failure hook gets the request's own logging object and no provider is called
#[tokio::test]
async fn read_log_an_id_denial_runs_the_failure_hook_on_the_request_state() {
    let (second, encoded, server) = by_id_server().await;
    let logs = record(&server);
    let capturing = Capturing::over(&server);
    let router = by_id_router(&server, Arc::<Capturing>::clone(&capturing));
    let caller = caller_through_key_stage(r#"{"user_id":"user-a","team_id":"team_a"}"#);
    let path = format!("/v1/responses/{encoded}");
    let request = provider_request(Method::GET, &path, "{}", &caller, "denied-call");
    let sent = timeout(Duration::from_secs(30), send(&router, request));
    let answer = sent.await.unwrap();
    drain_tasks(&server).await;
    assert_eq!(answer.status, 403);
    assert_eq!(
        answer.header("x-litellm-call-id").as_deref(),
        Some("denied-call")
    );
    let body = answer.json();
    assert_eq!(
        error_member(&body, "type"),
        JsonValue::String(String::from("permission_error"))
    );
    assert_eq!(logs.hooks.handed_failures().len(), 1);
    let handed = logs.hooks.failure_logging();
    assert_eq!(handed.len(), 1);
    // a mark written on the captured state after the call shows through the hook's object, so both are one state
    let shared = capturing.only();
    shared
        .lock()
        .unwrap()
        .model_call_details
        .insert(String::from("model"), text("denied-mark"));
    assert_eq!(handed[0].details().model.as_deref(), Some("denied-mark"));
    assert!(second.accept().now_or_never().is_none());
    assert!(logs.seen.of("success").is_empty());
}

// the pre-call step refuses before the route shares a logging object, so the hook runs on an HTTPException with no request state
async fn refused_read(server: &Arc<ServerState>) -> Answer {
    let processor: Arc<dyn ResponsesProcessor> = Capturing::over(server);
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
    let param = body.get("error").and_then(|error| error.get("param"));
    assert_eq!(
        param,
        Some(&JsonValue::Null),
        "ProxyException.to_dict writes param"
    );
    assert_eq!(
        error_member(&body, "code"),
        JsonValue::String(String::from("403"))
    );
    assert_eq!(logs.hooks.handed_failures().len(), 1);
    assert!(logs.hooks.failure_logging().is_empty());
    assert!(logs.seen.of("success").is_empty());
}

// the replacement HTTPException becomes a ProxyException envelope with the type its status stands for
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
    let body = answer.json();
    assert_eq!(
        error_member(&body, "message"),
        JsonValue::String(String::from("replaced"))
    );
    assert_eq!(
        error_member(&body, "type"),
        JsonValue::String(String::from("invalid_request_error"))
    );
    let param = body.get("error").and_then(|error| error.get("param"));
    assert_eq!(
        param,
        Some(&JsonValue::Null),
        "ProxyException.to_dict writes param"
    );
    assert_eq!(
        error_member(&body, "code"),
        JsonValue::String(String::from("418"))
    );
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
    assert!(logs.seen.of("success").is_empty());
    assert!(logs.seen.of("failure").is_empty());
}
