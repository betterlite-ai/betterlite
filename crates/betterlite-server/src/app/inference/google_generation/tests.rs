#![cfg(test)]

mod a2a_keys;

use std::collections::BTreeMap;
use std::fs;
use std::net::TcpListener;
use std::str;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::http::{HeaderMap, Request, StatusCode};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::genai_chat_input::GenAiInputError;
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use betterlite_openai::chat::ChatMessage;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_prompts::arguments::json::Json;
use betterlite_redact::secret::Redactor;
use betterlite_reporting::bug_report::notice::NOTICE_PREFIX;
use betterlite_vertex::genai::session::Entry;
use futures_util::future::BoxFuture;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use tempfile::NamedTempFile;
use tokio::time::sleep;
use tower::ServiceExt as _;
use tracing::subscriber::set_default;

use super::GoogleGeneration;
use super::direct::DirectCall;
use super::pipeline::VERSION;
use crate::api::genai_routes::ports::{
    GenaiRoutesState, TokenCountRequest, TokenCountResponse, TokenCounter, TranslateContents,
};
use crate::api::genai_routes::routes;
use crate::api::llm_api_exception::{LlmApiFailure, logged_model_id};
use crate::app::inference::google_sdk_call::GoogleSdkCall;
use crate::app::inference::json_tail::PipelineError;
use crate::app::inference::router_calls::router_calls;
use crate::failure_hook::hook::FailureHookInput;
use crate::failure_hook::ports::RequestStatus;
use crate::guardrails::callback_caps::errors::{HttpException, ProxyHookError};
use crate::guardrails::pre_call_hook::prompt::PromptTemplates;
use crate::messages_call::MessagesCallError;
use crate::messages_call::outcome::{MessagesDispatch as _, MessagesOutcome};
use crate::pre_call::failure::{PreCallError, PreCallFailure};
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::{PreCall, PreCallInput, PreCallOutput};
use crate::proxy_logging::ports::{
    DuringCall, HeadersCall, PreCall as HookPreCall, ProxyHooks, SuccessCall,
};
use crate::proxy_logging::state::callbacks::{
    install_hooks_service, install_request_status_writer,
};
use crate::proxy_logging::testing::{RecordingProxyHooks, RecordingStatusWriter};
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;
use crate::state::ServerState;
use crate::utility_routes::UtilityRouteError;

const CONFIG: &str = include_str!("fixtures/config.yaml");
const GEMINI_ANSWER: &str = include_str!("../google_sdk_call/fixtures/gemini_answer.json");
// git refuses a blank line at a file's end, so the blank line that ends the last event is added here
const GEMINI_STREAM: &str = concat!(
    include_str!("../google_sdk_call/fixtures/gemini_stream.sse"),
    "\n"
);
const GEMINI_DENIED: &str = include_str!("../google_sdk_call/fixtures/gemini_denied.json");
const JSON_HEADERS: [(&str, &str); 1] = [("content-type", "application/json")];
const SSE_HEADERS: [(&str, &str); 1] = [("content-type", "text/event-stream")];
const GENERATE: &str = "/v1beta/models/gemini-2.0-flash:generateContent";
const STREAM: &str = "/v1beta/models/gemini-2.0-flash:streamGenerateContent";
const DIRECT: &str = "/v1beta/models/gemini/gemini-2.0-flash:generateContent";
const UNKNOWN: &str = "/v1beta/models/unknown-model:generateContent";
const CONTENTS: &str = r#"[{"role":"user","parts":[{"text":"hi"}]}]"#;
const LOGGING: &str = r#"{"model":"gemini-2.0-flash","call_type":"agenerate_content","start_time":"2026-01-01T00:00:00+00:00","litellm_call_id":"call-1","function_id":""}"#;
const LOGGED_MODEL: &str = r#"{"model":"gemini-2.0-flash","call_type":"agenerate_content","start_time":"2026-01-01T00:00:00+00:00","litellm_call_id":"call-1","function_id":"","litellm_params":{"model_info":{"id":"logged-model"}}}"#;
const REDACTOR_KEY_LENGTH: usize = 20;
const GUARDRAIL_RECORD: &[u8] = br#"{"standard_logging_guardrail_information":[{"guardrail_name":"moderation","guardrail_status":"success"}]}"#;

// the route type, model and version one pre-call step was handed
type Seen = (RouteType, Option<String>, Option<String>);

// a pre-call step that hands the data back with a fresh logging object, or refuses it with a ProxyException
struct FakePreCall {
    init: &'static str,
    refusal: Option<ProxyException>,
    seen: Mutex<Vec<Seen>>,
}

impl FakePreCall {
    fn passing(init: &'static str) -> Self {
        Self {
            init,
            refusal: None,
            seen: Mutex::new(Vec::new()),
        }
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl PreCall<UserAPIKeyAuth> for FakePreCall {
    async fn pre_call(
        &self,
        input: PreCallInput<'_, UserAPIKeyAuth>,
    ) -> Result<PreCallOutput, PreCallError> {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((
                input.route_type,
                input.model.map(str::to_owned),
                input.version.map(str::to_owned),
            ));
        let mut data = input.data;
        if let Some(exception) = &self.refusal {
            data.insert(
                "litellm_call_id".to_owned(),
                JsonValue::from("call-refused"),
            );
            return Err(PreCallError {
                failure: PreCallFailure::Proxy(Box::new(exception.clone())),
                data,
            });
        }
        Ok(PreCallOutput {
            data,
            logging: logging_state(self.init),
        })
    }
}

// the recording hooks, with the data each during-call and failure hook was handed; the during hook can write metadata and wait before it answers
#[derive(Default)]
struct WatchedHooks {
    inner: RecordingProxyHooks,
    during_data: Mutex<Vec<JsonMap>>,
    during_metadata: Mutex<Option<JsonValue>>,
    during_delay: Mutex<Option<Duration>>,
    failure_data: Mutex<Vec<JsonMap>>,
}

impl ProxyHooks for WatchedHooks {
    fn pre_call_hook<'call>(
        &'call self,
        call: HookPreCall<'call>,
    ) -> BoxFuture<'call, Result<Option<JsonMap>, ProxyHookError>> {
        self.inner.pre_call_hook(call)
    }

    fn during_call_hook<'call>(
        &'call self,
        call: DuringCall<'call>,
    ) -> BoxFuture<'call, Result<(), ProxyHookError>> {
        self.during_data
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(call.data.clone());
        let written = self
            .during_metadata
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(metadata) = written {
            call.data.insert("metadata".to_owned(), metadata);
        }
        let delay = *self
            .during_delay
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let answer = self.inner.during_call_hook(call);
        Box::pin(async move {
            if let Some(pause) = delay {
                sleep(pause).await;
            }
            answer.await
        })
    }

    fn post_call_success_hook<'call>(
        &'call self,
        call: SuccessCall<'call>,
    ) -> BoxFuture<'call, Result<JsonValue, ProxyHookError>> {
        self.inner.post_call_success_hook(call)
    }

    fn post_call_failure_hook<'call>(
        &'call self,
        input: FailureHookInput<'call>,
    ) -> BoxFuture<'call, Option<HttpException>> {
        self.failure_data
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(input.request_data.clone());
        self.inner.post_call_failure_hook(input)
    }

    fn post_call_response_headers_hook<'call>(
        &'call self,
        call: HeadersCall<'call>,
    ) -> BoxFuture<'call, BTreeMap<String, String>> {
        self.inner.post_call_response_headers_hook(call)
    }

    fn set_prompt_templates(&self, templates: Arc<dyn PromptTemplates>) {
        self.inner.set_prompt_templates(templates);
    }
}

struct NoTranslation;

impl TranslateContents for NoTranslation {
    fn messages(
        &self,
        _model: &str,
        _contents: &Json,
    ) -> Result<Vec<ChatMessage>, GenAiInputError> {
        Ok(Vec::new())
    }
}

struct NoCounter;

#[async_trait]
impl TokenCounter for NoCounter {
    async fn count_tokens(
        &self,
        _request: &TokenCountRequest,
        _call_endpoint: bool,
    ) -> Result<Option<TokenCountResponse>, UtilityRouteError> {
        Ok(None)
    }
}

struct Harness {
    router: Router,
    hooks: Arc<WatchedHooks>,
    statuses: Arc<RecordingStatusWriter>,
    pre_call: Arc<FakePreCall>,
}

struct Answered {
    status: StatusCode,
    headers: HeaderMap,
    body: Bytes,
}

fn logging_state(init: &str) -> LoggingState {
    let parsed: LoggingInit = serde_json::from_str(init).unwrap();
    let mut correlation = CorrelationContext::default();
    let setup = CorrelationSetup {
        context: &mut correlation,
        settings: CorrelationSettings::default(),
    };
    LoggingState::new(
        parsed,
        setup,
        &Redactor::new(REDACTOR_KEY_LENGTH).unwrap(),
        || "trace-1".to_owned(),
        || Duration::ZERO,
    )
    .unwrap()
}

fn upstream(status: &str, headers: &[(&str, &str)], body: &str) -> Serving {
    serve(reply(status, headers, body), Duration::ZERO).unwrap()
}

fn configured(gemini: &Serving, extra: &str) -> Arc<ServerState> {
    let variables = BTreeMap::new();
    let source = format!("{CONFIG}{extra}").replace("GEMINI_HOST", &gemini.address.to_string());
    let config = ConfigLoader {
        lookup: variables.clone(),
    }
    .load(&source)
    .unwrap();
    let executor = chat_executor(&config, &variables, StdRng::seed_from_u64(5)).unwrap();
    let memory = shared(
        Arc::clone(&executor.model_cost),
        executor.client.clone(),
        variables,
    )
    .unwrap();
    Arc::new(ServerState::new(
        &config,
        Arc::new(executor),
        Arc::new(memory),
    ))
}

fn installed(gemini: &Serving) -> Arc<ServerState> {
    let state = configured(gemini, "");
    assert!(
        state
            .shared
            .router
            .install_from_config(&state.config, false, RouterConstruction::default())
            .unwrap()
    );
    state
}

fn generation(state: &Arc<ServerState>, pre_call: &Arc<FakePreCall>) -> GoogleGeneration {
    let calls = router_calls(state).unwrap();
    GoogleGeneration {
        state: Arc::clone(state),
        pre_call: Arc::<FakePreCall>::clone(pre_call),
        sdk_call: Arc::new(
            GoogleSdkCall::new(state, &BTreeMap::new(), Arc::clone(&state.executor)).unwrap(),
        ),
        generic: Arc::clone(&calls.generic),
    }
}

fn harness(state: &Arc<ServerState>, step: FakePreCall) -> Harness {
    let hooks = Arc::new(WatchedHooks::default());
    install_hooks_service(
        &state.shared.proxy_logging,
        Arc::<WatchedHooks>::clone(&hooks),
    );
    let statuses = Arc::new(RecordingStatusWriter::default());
    install_request_status_writer(
        &state.shared.proxy_logging,
        Arc::<RecordingStatusWriter>::clone(&statuses),
    );
    let pre_call = Arc::new(step);
    let router = routes::<UserAPIKeyAuth>(GenaiRoutesState {
        generation: Arc::new(generation(state, &pre_call)),
        translator: Arc::new(NoTranslation),
        token_counter: Arc::new(NoCounter),
        include_call_id_in_error_body: false,
    });
    Harness {
        router,
        hooks,
        statuses,
        pre_call,
    }
}

fn caller() -> UserAPIKeyAuth {
    UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap()
}

async fn post(router: Router, path: &str, text: &str) -> Answered {
    let request = Request::post(path)
        .header("content-type", "application/json")
        .extension(caller())
        .body(Body::from(text.to_owned()))
        .unwrap();
    let response = router.oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    Answered {
        status,
        headers,
        body,
    }
}

// what the request answered and the log lines it wrote, through a file the subscriber shares
async fn logged<F>(request: F) -> (Answered, String)
where
    F: Future<Output = Answered> + Send,
{
    let sink = NamedTempFile::new().unwrap();
    let writer = Arc::new(sink.reopen().unwrap());
    let guard = set_default(
        tracing_subscriber::fmt()
            .with_ansi(false)
            .without_time()
            .with_writer(writer)
            .finish(),
    );
    let answered = request.await;
    drop(guard);
    (answered, fs::read_to_string(sink.path()).unwrap())
}

fn header<'map>(headers: &'map HeaderMap, name: &str) -> Option<&'map str> {
    let value = headers.get(name)?;
    value.to_str().ok()
}

fn during_writes(harness: &Harness, metadata: JsonValue) {
    *harness
        .hooks
        .during_metadata
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Some(metadata);
}

fn json(bytes: &[u8]) -> JsonValue {
    serde_json::from_slice(bytes).unwrap()
}

fn error_message(answered: &Answered) -> String {
    json(&answered.body)
        .pointer("/error/message")
        .and_then(JsonValue::as_str)
        .unwrap()
        .to_owned()
}

fn direct_body(gemini: &Serving, extra: &str) -> String {
    format!(
        r#"{{"contents":{CONTENTS},"api_key":"studio-key","api_base":"http://{}"{extra}}}"#,
        gemini.address
    )
}

fn plain_body(extra: &str) -> String {
    format!(r#"{{"contents":{CONTENTS}{extra}}}"#)
}

#[tokio::test]
async fn generate_content_reaches_the_deployment_through_the_router() {
    let gemini = upstream("200 OK", &JSON_HEADERS, GEMINI_ANSWER);
    let state = installed(&gemini);
    let harness = harness(&state, FakePreCall::passing(LOGGING));
    let body = plain_body(r#","generationConfig":{"temperature":0.5}"#);
    let answered = post(harness.router, GENERATE, &body).await;
    assert_eq!(answered.status, StatusCode::OK, "{:?}", answered.body);
    let expected: JsonValue = serde_json::from_str(GEMINI_ANSWER).unwrap();
    assert_eq!(
        json(&answered.body).get("candidates"),
        expected.get("candidates")
    );
    assert_eq!(
        header(&answered.headers, "x-litellm-model-id"),
        Some("gemini-deployment")
    );
    assert_eq!(
        header(&answered.headers, "x-litellm-call-id"),
        Some("call-1")
    );
    let sent = gemini.finish().unwrap();
    assert!(
        sent.line
            .contains("/models/gemini-2.0-flash:generateContent")
    );
    assert!(sent.body.contains("hi"), "{}", sent.body);
    assert!(sent.body.contains("temperature"), "{}", sent.body);
}

#[tokio::test]
async fn the_router_call_runs_the_pre_call_step_and_each_hook_once() {
    let gemini = upstream("200 OK", &JSON_HEADERS, GEMINI_ANSWER);
    let state = installed(&gemini);
    let harness = harness(&state, FakePreCall::passing(LOGGING));
    let answered = post(harness.router, GENERATE, &plain_body("")).await;
    assert_eq!(answered.status, StatusCode::OK, "{:?}", answered.body);
    let expected_seen = vec![(
        RouteType::GenerateContent,
        Some("gemini-2.0-flash".to_owned()),
        Some(VERSION.to_owned()),
    )];
    assert_eq!(harness.pre_call.seen(), expected_seen);
    let calls = harness.hooks.inner.calls();
    assert!(matches!(
        calls.during.as_slice(),
        [HookCallType::Known(CallType::AgenerateContent)]
    ));
    assert_eq!(calls.successes, 1);
    assert_eq!(calls.headers, 1);
    assert_eq!(calls.failures, 0);
    assert_eq!(
        harness.statuses.statuses(),
        vec![("call-1".to_owned(), RequestStatus::Success)]
    );
}

#[rstest]
#[case::renamed(
    r#","generationConfig":{"temperature":0.5}"#,
    Some(r#"{"temperature":0.5}"#),
    false
)]
#[case::both_kept(
    r#","generationConfig":{"temperature":0.5},"config":{"topK":2}"#,
    Some(r#"{"topK":2}"#),
    true
)]
#[case::neither("", None, false)]
#[tokio::test]
async fn generation_config_becomes_config_only_when_config_is_absent(
    #[case] extra: &str,
    #[case] config: Option<&str>,
    #[case] keeps_generation_config: bool,
) {
    let gemini = upstream("200 OK", &JSON_HEADERS, GEMINI_ANSWER);
    let state = installed(&gemini);
    let harness = harness(&state, FakePreCall::passing(LOGGING));
    let answered = post(harness.router, GENERATE, &plain_body(extra)).await;
    assert_eq!(answered.status, StatusCode::OK);
    let during = harness
        .hooks
        .during_data
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let data = during.first().unwrap();
    let expected = config.map(|text| serde_json::from_str::<JsonValue>(text).unwrap());
    assert_eq!(data.get("config"), expected.as_ref());
    assert_eq!(
        data.contains_key("generationConfig"),
        keeps_generation_config
    );
}

#[tokio::test]
async fn stream_generate_content_answers_the_frames_byte_for_byte() {
    let gemini = upstream("200 OK", &SSE_HEADERS, GEMINI_STREAM);
    let state = installed(&gemini);
    let harness = harness(&state, FakePreCall::passing(LOGGING));
    let answered = post(harness.router, STREAM, &plain_body("")).await;
    assert_eq!(answered.status, StatusCode::OK);
    let text = str::from_utf8(&answered.body).unwrap();
    assert_eq!(text, GEMINI_STREAM);
    assert!(!text.contains("[DONE]"));
    assert_eq!(
        header(&answered.headers, "x-litellm-call-id"),
        Some("call-1")
    );
    assert_eq!(
        header(&answered.headers, "x-litellm-model-id"),
        Some("gemini-deployment")
    );
    let sent = gemini.finish().unwrap();
    assert!(
        sent.line
            .contains("/models/gemini-2.0-flash:streamGenerateContent"),
        "{}",
        sent.line
    );
    assert_eq!(
        harness.pre_call.seen().first().map(|seen| seen.0),
        Some(RouteType::GenerateContentStream)
    );
    let calls = harness.hooks.inner.calls();
    assert!(matches!(
        calls.during.as_slice(),
        [HookCallType::Known(CallType::AgenerateContentStream)]
    ));
    assert_eq!(calls.headers, 1);
    assert_eq!(calls.successes, 0);
}

#[tokio::test]
async fn an_unknown_model_is_the_invalid_model_name_400() {
    let gemini = upstream("200 OK", &JSON_HEADERS, GEMINI_ANSWER);
    let state = installed(&gemini);
    let harness = harness(&state, FakePreCall::passing(LOGGING));
    let answered = post(harness.router, UNKNOWN, &plain_body("")).await;
    assert_eq!(answered.status, StatusCode::BAD_REQUEST);
    let message = error_message(&answered);
    assert!(
        message.starts_with("agenerate_content: Invalid model name passed in model=unknown-model"),
        "{message}"
    );
    assert_eq!(
        header(&answered.headers, "x-litellm-call-id"),
        Some("call-1")
    );
    assert_eq!(harness.hooks.inner.calls().failures, 1);
    assert!(matches!(gemini.finish(), Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn without_a_router_a_body_with_api_key_and_api_base_takes_the_direct_branch() {
    let gemini = upstream("200 OK", &JSON_HEADERS, GEMINI_ANSWER);
    let state = configured(&gemini, "");
    let harness = harness(&state, FakePreCall::passing(LOGGING));
    let answered = post(harness.router, DIRECT, &direct_body(&gemini, "")).await;
    assert_eq!(answered.status, StatusCode::OK, "{:?}", answered.body);
    assert!(json(&answered.body).get("candidates").is_some());
    let sent = gemini.finish().unwrap();
    assert!(
        sent.line
            .contains("/models/gemini-2.0-flash:generateContent"),
        "{}",
        sent.line
    );
}

#[tokio::test]
async fn without_a_router_a_body_without_api_key_or_api_base_names_no_model() {
    let gemini = upstream("200 OK", &JSON_HEADERS, GEMINI_ANSWER);
    let state = configured(&gemini, "");
    let harness = harness(&state, FakePreCall::passing(LOGGING));
    let answered = post(harness.router, DIRECT, &plain_body("")).await;
    assert_eq!(answered.status, StatusCode::BAD_REQUEST);
    assert!(
        error_message(&answered).starts_with("agenerate_content: Invalid model name passed in"),
        "{}",
        error_message(&answered)
    );
    assert!(matches!(gemini.finish(), Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn include_guardrail_response_attaches_guardrail_information() {
    let gemini = upstream("200 OK", &JSON_HEADERS, GEMINI_ANSWER);
    let state = installed(&gemini);
    let harness = harness(&state, FakePreCall::passing(LOGGING));
    let body = plain_body(r#","litellm_metadata":{"include_guardrail_response":true}"#);
    let answered = post(harness.router, GENERATE, &body).await;
    assert_eq!(answered.status, StatusCode::OK, "{:?}", answered.body);
    let document = json(&answered.body);
    assert_eq!(
        document.get("guardrail_information"),
        Some(&JsonValue::Array(Vec::new()))
    );
    assert!(document.get("_hidden_params").is_none());
}

#[tokio::test]
async fn an_answer_over_the_response_size_limit_is_the_size_400() {
    let gemini = upstream("200 OK", &JSON_HEADERS, GEMINI_ANSWER);
    let state = configured(
        &gemini,
        "general_settings:\n  max_response_size_mb: 0.0001\n",
    );
    let harness = harness(&state, FakePreCall::passing(LOGGING));
    let answered = post(harness.router, DIRECT, &direct_body(&gemini, "")).await;
    assert_eq!(answered.status, StatusCode::BAD_REQUEST);
    let message = error_message(&answered);
    assert!(
        message.starts_with("Response size is too large"),
        "{message}"
    );
    assert_eq!(
        header(&answered.headers, "x-litellm-call-id"),
        Some("call-1")
    );
}

#[tokio::test]
async fn a_success_hook_rewrite_and_callback_headers_reach_the_answer() {
    let gemini = upstream("200 OK", &JSON_HEADERS, GEMINI_ANSWER);
    let state = installed(&gemini);
    let harness = harness(&state, FakePreCall::passing(LOGGING));
    let rewritten = json(
        br#"{"candidates":[],"_hidden_params":{"additional_headers":{"x-ratelimit-remaining":"9"}}}"#,
    );
    harness.hooks.inner.set_success(Ok(rewritten));
    let callback = BTreeMap::from([
        ("x-callback".to_owned(), "1".to_owned()),
        ("bad header".to_owned(), "2".to_owned()),
    ]);
    harness.hooks.inner.set_headers(callback);
    let answered = post(harness.router, GENERATE, &plain_body("")).await;
    assert_eq!(answered.status, StatusCode::OK);
    assert_eq!(json(&answered.body), json(br#"{"candidates":[]}"#));
    assert_eq!(header(&answered.headers, "x-callback"), Some("1"));
    assert_eq!(
        header(&answered.headers, "x-ratelimit-remaining"),
        Some("9")
    );
    assert!(answered.headers.get("bad header").is_none());
}

#[tokio::test]
async fn a_provider_401_is_a_proxy_exception_with_its_status_and_message() {
    let gemini = upstream("401 Unauthorized", &JSON_HEADERS, GEMINI_DENIED);
    let state = configured(&gemini, "");
    let harness = harness(&state, FakePreCall::passing(LOGGED_MODEL));
    let answered = post(harness.router, DIRECT, &direct_body(&gemini, "")).await;
    assert_eq!(answered.status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        error_message(&answered),
        "gemini: the Vertex AI credentials were rejected"
    );
    assert_eq!(
        header(&answered.headers, "x-litellm-model-id"),
        Some("logged-model")
    );
    assert_eq!(
        header(&answered.headers, "x-litellm-call-id"),
        Some("call-1")
    );
    assert_eq!(harness.hooks.inner.calls().failures, 1);
    assert!(harness.statuses.statuses().is_empty());
}

#[tokio::test]
async fn a_router_deployment_failure_carries_no_model_id_header() {
    let gemini = upstream("401 Unauthorized", &JSON_HEADERS, GEMINI_DENIED);
    let state = installed(&gemini);
    let harness = harness(&state, FakePreCall::passing(LOGGING));
    let answered = post(harness.router, GENERATE, &plain_body("")).await;
    assert_eq!(answered.status, StatusCode::UNAUTHORIZED);
    assert_eq!(header(&answered.headers, "x-litellm-model-id"), None);
    assert_eq!(
        header(&answered.headers, "x-litellm-call-id"),
        Some("call-1")
    );
}

// a negative timeout is no duration, so the SDK call raises a plain Exception before any request
#[rstest]
#[case::plain_sdk_error(r#","timeout":-1.0"#, StatusCode::INTERNAL_SERVER_ERROR, true)]
#[case::provider_status("", StatusCode::UNAUTHORIZED, false)]
#[tokio::test]
async fn only_a_plain_sdk_error_logs_the_bug_report_notice(
    #[case] extra: &str,
    #[case] expected: StatusCode,
    #[case] notice: bool,
) {
    let gemini = upstream("401 Unauthorized", &JSON_HEADERS, GEMINI_DENIED);
    let state = configured(&gemini, "");
    let harness = harness(&state, FakePreCall::passing(LOGGING));
    let body = direct_body(&gemini, extra);
    let (answered, logs) = logged(post(harness.router, DIRECT, &body)).await;
    assert_eq!(answered.status, expected, "{:?}", answered.body);
    assert_eq!(logs.contains(NOTICE_PREFIX), notice, "{logs}");
}

#[tokio::test]
async fn a_pre_call_proxy_exception_passes_through_with_its_headers() {
    let gemini = upstream("200 OK", &JSON_HEADERS, GEMINI_ANSWER);
    let state = installed(&gemini);
    let refusal = ProxyException::new(ProxyExceptionInit {
        message: "the key may not call this model".to_owned(),
        error_type: "auth_error".to_owned(),
        param: None,
        code: ExceptionCode::Status(403),
        headers: BTreeMap::from([("x-refusal".to_owned(), "1".to_owned())]),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    });
    let pre_call = FakePreCall {
        refusal: Some(refusal),
        ..FakePreCall::passing(LOGGING)
    };
    let harness = harness(&state, pre_call);
    let answered = post(harness.router, GENERATE, &plain_body("")).await;
    assert_eq!(answered.status, StatusCode::FORBIDDEN);
    assert_eq!(error_message(&answered), "the key may not call this model");
    assert_eq!(header(&answered.headers, "x-refusal"), Some("1"));
    assert_eq!(
        header(&answered.headers, "x-litellm-call-id"),
        Some("call-refused")
    );
    let calls = harness.hooks.inner.calls();
    assert!(calls.during.is_empty());
    assert_eq!(calls.failures, 1);
    assert!(matches!(gemini.finish(), Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn a_failing_during_call_hook_stops_the_call() {
    let gemini = upstream("200 OK", &JSON_HEADERS, GEMINI_ANSWER);
    let state = installed(&gemini);
    let harness = harness(&state, FakePreCall::passing(LOGGING));
    harness.hooks.inner.set_during(Err(ProxyHookError::Http {
        status: 400,
        detail: "blocked by moderation".to_owned(),
    }));
    let answered = post(harness.router, GENERATE, &plain_body("")).await;
    assert_eq!(answered.status, StatusCode::BAD_REQUEST);
    assert_eq!(error_message(&answered), "blocked by moderation");
    assert!(harness.statuses.statuses().is_empty());
    assert!(matches!(gemini.finish(), Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn a_during_hook_guardrail_record_reaches_the_answer() {
    let gemini = upstream("200 OK", &JSON_HEADERS, GEMINI_ANSWER);
    let state = installed(&gemini);
    let harness = harness(&state, FakePreCall::passing(LOGGING));
    during_writes(&harness, json(GUARDRAIL_RECORD));
    let body = plain_body(r#","litellm_metadata":{"include_guardrail_response":true}"#);
    let answered = post(harness.router, GENERATE, &body).await;
    assert_eq!(answered.status, StatusCode::OK, "{:?}", answered.body);
    let expected = json(br#"[{"guardrail_name":"moderation","guardrail_status":"success"}]"#);
    assert_eq!(
        json(&answered.body).get("guardrail_information"),
        Some(&expected)
    );
}

#[tokio::test]
async fn a_during_hook_guardrail_record_reaches_the_failure_hook() {
    let gemini = upstream("200 OK", &JSON_HEADERS, GEMINI_ANSWER);
    let state = installed(&gemini);
    let harness = harness(&state, FakePreCall::passing(LOGGING));
    during_writes(&harness, json(GUARDRAIL_RECORD));
    harness.hooks.inner.set_during(Err(ProxyHookError::Http {
        status: 400,
        detail: "blocked by moderation".to_owned(),
    }));
    let answered = post(harness.router, GENERATE, &plain_body("")).await;
    assert_eq!(answered.status, StatusCode::BAD_REQUEST);
    let failed = harness
        .hooks
        .failure_data
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let recorded = failed
        .first()
        .and_then(|data| data.get("metadata"))
        .and_then(|metadata| metadata.get("standard_logging_guardrail_information"));
    let written = json(GUARDRAIL_RECORD);
    assert_eq!(
        recorded,
        written.get("standard_logging_guardrail_information")
    );
}

#[tokio::test]
async fn a_during_hook_failing_while_the_direct_call_waits_keeps_the_logged_model_id() {
    // a listener that never accepts, so the SDK call is still waiting when the hook fails
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = silent.local_addr().unwrap();
    let gemini = upstream("200 OK", &JSON_HEADERS, GEMINI_ANSWER);
    let state = configured(&gemini, "");
    let harness = harness(&state, FakePreCall::passing(LOGGED_MODEL));
    *harness
        .hooks
        .during_delay
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Some(Duration::from_millis(200));
    harness.hooks.inner.set_during(Err(ProxyHookError::Http {
        status: 400,
        detail: "blocked by moderation".to_owned(),
    }));
    let body = format!(
        r#"{{"contents":{CONTENTS},"api_key":"studio-key","api_base":"http://{address}"}}"#
    );
    let answered = post(harness.router, DIRECT, &body).await;
    assert_eq!(answered.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        header(&answered.headers, "x-litellm-model-id"),
        Some("logged-model")
    );
    drop(silent);
}

#[tokio::test]
async fn user_config_runs_on_its_own_router_on_the_generation_route() {
    let gemini = upstream("200 OK", &JSON_HEADERS, GEMINI_ANSWER);
    let state = installed(&gemini);
    let harness = harness(&state, FakePreCall::passing(LOGGING));
    let body = plain_body(r#","user_config":{"model_list":[]}"#);
    let answered = post(harness.router, GENERATE, &body).await;
    // the user's router lists no deployment, so config.yaml's Gemini row never answers
    assert_eq!(answered.status, StatusCode::BAD_REQUEST);
    let message = error_message(&answered);
    assert!(
        message.contains("There are no healthy deployments for this model"),
        "{message}"
    );
    assert!(matches!(gemini.finish(), Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn a_dispatch_finds_no_logging_state_once_it_is_lent_out() {
    let gemini = upstream("200 OK", &JSON_HEADERS, GEMINI_ANSWER);
    let state = configured(&gemini, "");
    let direct = DirectCall {
        sdk_call: Arc::new(
            GoogleSdkCall::new(&state, &BTreeMap::new(), Arc::clone(&state.executor)).unwrap(),
        ),
        entry: Entry::Await,
        logging: Arc::new(Mutex::new(None)),
    };
    let Err(MessagesCallError::Context(context)) = direct.dispatch(JsonMap::new(), None).await
    else {
        panic!("a dispatch without its logging state did not fail");
    };
    assert_eq!(context.status, 500);
    assert!(matches!(gemini.finish(), Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn a_dispatch_hands_the_logging_state_back_after_the_call() {
    let gemini = upstream("200 OK", &JSON_HEADERS, GEMINI_ANSWER);
    let state = configured(&gemini, "");
    let logging = Arc::new(Mutex::new(Some(logging_state(LOGGING))));
    let direct = DirectCall {
        sdk_call: Arc::new(
            GoogleSdkCall::new(&state, &BTreeMap::new(), Arc::clone(&state.executor)).unwrap(),
        ),
        entry: Entry::Await,
        logging: Arc::clone(&logging),
    };
    let mut data: JsonMap = serde_json::from_str(&direct_body(&gemini, "")).unwrap();
    data.insert(
        "model".to_owned(),
        JsonValue::from("gemini/gemini-2.0-flash"),
    );
    let outcome = direct.dispatch(data, None).await.unwrap();
    assert!(matches!(outcome, MessagesOutcome::Message { .. }));
    assert!(
        logging
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    );
}

#[rstest]
#[case::model_info(r#""litellm_params":{"model_info":{"id":"direct"}}"#, Some("direct"))]
#[case::metadata(
    r#""litellm_params":{"metadata":{"model_info":{"id":"nested"}}}"#,
    Some("nested")
)]
#[case::model_info_first(
    r#""litellm_params":{"model_info":{"id":"direct"},"metadata":{"model_info":{"id":"nested"}}}"#,
    Some("direct")
)]
#[case::empty_id_falls_back(
    r#""litellm_params":{"model_info":{"id":""},"metadata":{"model_info":{"id":"nested"}}}"#,
    Some("nested")
)]
#[case::empty_id(r#""litellm_params":{"model_info":{"id":""}}"#, None)]
#[case::id_not_text(r#""litellm_params":{"model_info":{"id":7}}"#, None)]
#[case::info_not_object(r#""litellm_params":{"model_info":"direct"}"#, None)]
#[case::metadata_not_object(r#""litellm_params":{"metadata":"nested"}"#, None)]
#[case::absent(r#""litellm_params":{}"#, None)]
fn the_failure_model_id_reads_the_logging_object(
    #[case] fields: &str,
    #[case] expected: Option<&str>,
) {
    let init = format!(
        r#"{{"model":"m","call_type":"agenerate_content","start_time":"2026-01-01T00:00:00+00:00","litellm_call_id":"call-1","function_id":"",{fields}}}"#
    );
    let state = logging_state(&init);
    assert_eq!(logged_model_id(&state).as_deref(), expected);
}

#[test]
fn a_pipeline_error_is_a_plain_failure_with_no_status() {
    let unreadable = serde_json::from_str::<JsonMap>("[").unwrap_err();
    let failure = LlmApiFailure::from(PipelineError::from(unreadable));
    let LlmApiFailure::Other(plain) = failure else {
        panic!("a pipeline error is no plain failure");
    };
    assert_eq!(plain.status, None);
    assert!(
        plain
            .message
            .starts_with("a JSON value the pipeline carries could not be converted"),
        "{}",
        plain.message
    );
}
