#![cfg(test)]

mod fakes;
mod support;

use std::error::Error as _;
use std::sync::{Arc, PoisonError};
use std::time::{Duration, SystemTime};

use betterlite_context::call_context::{BillingPolicy, CallState, Phase};
use betterlite_http::interactions::base::Params;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_logging::logging_state::LoggingState;
use rstest::rstest;
use secrecy::ExposeSecret as _;
use serde_json::Number;
use tokio::sync::Notify;
use tokio::task::yield_now;
use tokio::time::timeout;
use uuid::Uuid;

use super::error::InteractionCreateError;
use super::native::provider_id;
use super::polling::{PollSchedule, schedule};
use super::prepare::{PrepareOptions, PreparedConfig, prepare};
use super::request::{InteractionConfigLookup as _, InteractionEndpoint, PollingDeps};
use super::{CreateAnswer, acreate, create};
use crate::api::api_boundaries::ApiLimits;
use crate::api::interactions::create::tests::fakes::{Operation, Plan, RESPONSES_POLLABLE_BODY};
use crate::api::interactions::create::tests::support::{
    AsyncHarness, Config, FixtureRequest, INTERACTION_BODY, Lookup, ResolutionFixture, SyncHarness,
    fetch_error, fetch_terminal, long_poll_settings, reservation, reservation_kwargs, text,
};
use crate::api::interactions::utils::selection::{InteractionConfigs, InteractionsProvider};
use betterlite_error::error::ErrorClass;
use betterlite_interactions::poll_settings::PollSettings;
use betterlite_interactions::types::interaction::InteractionInput;
use betterlite_interactions::types::json::{Json as InteractionJson, Object as InteractionObject};
use betterlite_interactions::types::response::InteractionsApiResponse;
use betterlite_interactions::types::tools::Tool;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use indexmap::IndexMap;

mod credential;
mod errors;
mod forwarding;
mod guards;
mod limits;
mod routing;
mod transport;

fn prepared_config(request: &FixtureRequest, lookup: &Lookup) -> PreparedConfig<Config> {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).expect("the redactor builds");
    let endpoint = InteractionEndpoint::default();
    prepare::<Lookup, fakes::OperationError>(
        &request.request(),
        lookup,
        PrepareOptions {
            resolution: &context,
            redactor: &redactor,
            endpoint: &endpoint,
            limits: ApiLimits::default(),
            call_state: None,
            pre_resolve: false,
        },
    )
    .expect("the request prepares")
}

fn native_fixture(body: &str) -> Serving {
    serve(reply("200 OK", &[], body), Duration::ZERO).expect("the fixture serves")
}

fn assert_native_request_line(serving: Serving) {
    let recorded = serving.finish().expect("the native response server exits");
    assert_eq!(recorded.line, "POST /v1beta/interactions HTTP/1.1");
}

fn native_request() -> FixtureRequest {
    let mut request = FixtureRequest::default()
        .model("gemini-2.5-flash")
        .provider("gemini");
    request.background = Some(false);
    request
}

fn openai_request() -> FixtureRequest {
    FixtureRequest::default()
        .model("openai/gpt-4o")
        .provider("openai")
}

fn streaming_bridge_request() -> FixtureRequest {
    let mut request = openai_request().kwarg(
        "litellm_metadata",
        Json::Object(IndexMap::from([(String::from("trace"), text("t1"))])),
    );
    request.stream = Some(true);
    request
}

const fn short_poll_settings() -> PollSettings {
    let mut settings = long_poll_settings();
    settings.initial_interval = Duration::from_millis(1);
    settings.max_interval = Duration::from_millis(1);
    settings.timeout = Duration::from_secs(1);
    settings
}

fn attach_reservation(harness: &AsyncHarness) {
    let mut held = harness
        .logging
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let logging = &mut held.as_mut().expect("the logging state is present").logging;
    logging.model_call_details.insert(
        String::from("litellm_params"),
        Json::Object(reservation_kwargs()),
    );
}

fn pollable_request() -> FixtureRequest {
    let mut request = openai_request()
        .kwarg("api_base", text("http://malicious.invalid"))
        .kwarg("api_key", text("malicious-key"));
    request.stream = Some(false);
    request
}

fn assert_pollable_operation(operation: &Operation) {
    let calls = operation.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].context, "poll context");
    assert!(calls[0].asynchronous);
    assert_eq!(calls[0].request.stream, Some(false));
    assert_eq!(
        calls[0].request.passthrough.get("custom_llm_provider"),
        Some(&JsonValue::Text(String::from("openai")))
    );
    assert_eq!(
        calls[0].request.passthrough.get("api_base"),
        Some(&JsonValue::Text(String::from("https://poll.example")))
    );
    assert_eq!(calls[0].request.api_key.as_deref(), Some("poll-key"));
    assert!(!calls[0].request.passthrough.contains_key("api_key"));
    let rendered = format!("{:?}", calls[0].request.passthrough);
    assert!(!rendered.contains("malicious"));
}

async fn assert_async_poll(harness: &AsyncHarness, notify: &Notify) {
    let poll = harness
        .registry
        .active_poll("resp_poll")
        .expect("the pollable response schedules polling");
    assert_eq!(poll.custom_llm_provider, "openai");
    assert_eq!(poll.api_base.as_deref(), Some("https://poll.example"));
    assert_eq!(
        poll.api_key
            .as_ref()
            .map(|key| key.expose_secret().to_owned()),
        Some(String::from("poll-key"))
    );
    timeout(Duration::from_secs(1), notify.notified())
        .await
        .expect("the poll releases the budget reservation");
    assert_eq!(harness.release.released(), vec![reservation()]);
}

fn rich_generation_config() -> InteractionObject {
    InteractionObject::from([
        (
            String::from("temperature"),
            InteractionJson::Number(Number::from_f64(0.5_f64).expect("a finite temperature")),
        ),
        (
            String::from("top_p"),
            InteractionJson::Number(Number::from_f64(0.9_f64).expect("a finite top_p")),
        ),
        (
            String::from("max_output_tokens"),
            InteractionJson::Number(Number::from(64_i64)),
        ),
    ])
}

fn rich_tools() -> Vec<Tool> {
    vec![Tool::GoogleSearch]
}

fn rich_bridge_request() -> FixtureRequest {
    let mut request = FixtureRequest::default()
        .model("openai/gpt-4o")
        .provider("openai")
        .kwarg(
            "metadata",
            Json::Object(IndexMap::from([(String::from("trace"), text("t1"))])),
        )
        .kwarg("user", text("u1"));
    request.input = Some(InteractionInput::Text(String::from("hello")));
    request.system_instruction = Some(String::from("be brief"));
    request.tools = Some(rich_tools());
    request.generation_config = Some(rich_generation_config());
    request.background = Some(false);
    request
        .extra_headers
        .insert(String::from("x-test"), String::from("yes"));
    request.extra_body = Some(Params::from([(
        String::from("extra"),
        JsonValue::Text(String::from("body")),
    )]));
    request.timeout = Some(Duration::from_secs(3));
    request
}

fn assert_native_logging(logging: &LoggingState) {
    assert_eq!(logging.model, "gemini-2.5-flash");
    assert_eq!(logging.custom_llm_provider.as_deref(), Some("gemini"));
    assert_eq!(
        logging.optional_params.get("background"),
        Some(&Json::Bool(false))
    );
}

fn assert_async_native_logging(harness: &AsyncHarness) {
    let held = harness
        .logging
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let state = held.as_ref().expect("the logging state is present");
    assert_native_logging(&state.logging);
}

fn assert_native_response_seen(config: &Config) {
    let calls = config.calls();
    let [call] = calls.as_slice() else {
        panic!("the native provider transforms exactly one response");
    };
    assert_eq!(call.model.as_deref(), Some("gemini-2.5-flash"));
    assert_eq!(call.status, 200_u16);
    assert_eq!(call.input, "");
}

fn assert_bridge_bad_request(class: &ErrorClass) {
    let ErrorClass::BadRequest(details) = class else {
        panic!("the operation error becomes a bad request");
    };
    assert!(details.message.contains("refused"));
}

fn assert_bridge_completion_kwargs(kwargs: &Params) {
    assert_eq!(
        kwargs.get("input"),
        Some(&JsonValue::Text(String::from("hello")))
    );
    assert_eq!(kwargs.get("background"), Some(&JsonValue::Bool(false)));
    assert_eq!(
        kwargs.get("extra_body"),
        Some(&JsonValue::Object(IndexMap::from([(
            String::from("extra"),
            JsonValue::Text(String::from("body")),
        )])))
    );
    assert!(matches!(kwargs.get("timeout"), Some(JsonValue::Number(_))));
    let Some(JsonValue::Object(headers)) = kwargs.get("extra_headers") else {
        panic!("the error context preserves extra headers");
    };
    assert_eq!(
        headers.get("x-test"),
        Some(&JsonValue::Text(String::from("yes")))
    );
}

#[test]
fn sync_create_dispatches_unsupported_provider_to_responses() {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let mut harness = SyncHarness::new();
    let lookup = Lookup::new(None);
    let operation = Operation::new();
    let mut request = FixtureRequest::default()
        .model("openai/gpt-4o")
        .provider("openai");
    request.stream = Some(false);
    request.store = Some(false);
    request.background = Some(false);

    let answer = create(
        harness.deps(&context),
        &lookup,
        &operation,
        String::from("sync context"),
        &request.request(),
    )
    .expect("the Responses bridge should return a response");

    assert!(matches!(answer, CreateAnswer::Complete(_)));
    assert_eq!(operation.calls().len(), 1);
    assert_eq!(operation.calls()[0].context, "sync context");
    assert!(!operation.calls()[0].asynchronous);
    assert_eq!(operation.calls()[0].request.model, "gpt-4o");
    assert_eq!(operation.calls()[0].request.stream, Some(false));
    assert_eq!(operation.calls()[0].request.store, Some(false));
    assert!(lookup.seen().is_empty());
}

#[test]
fn sync_create_returns_a_responses_stream() {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let mut harness = SyncHarness::new();
    let lookup = Lookup::new(None);
    let operation = Operation::new().with_sync(Plan::Stream);
    let request = streaming_bridge_request();

    let answer = create(
        harness.deps(&context),
        &lookup,
        &operation,
        String::from("stream context"),
        &request.request(),
    )
    .expect("the Responses bridge returns a stream");

    let CreateAnswer::Bridge(iterator) = answer else {
        panic!("the Responses bridge streams its answer");
    };
    let state = &iterator.state;
    assert_eq!(state.model, "gpt-4o");
    assert_eq!(state.custom_llm_provider.as_deref(), Some("openai"));
    assert_eq!(
        state.litellm_metadata.get("trace"),
        Some(&JsonValue::Text(String::from("t1")))
    );
    let calls = operation.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].request.stream, Some(true));
    assert_eq!(
        calls[0].request.passthrough.get("custom_llm_provider"),
        Some(&JsonValue::Text(String::from("openai")))
    );
}

#[test]
fn matching_agent_model_is_cleared_before_native_config_lookup() {
    let config = Arc::new(Config::default());
    let lookup = Lookup::new(Some(config));
    let mut request = FixtureRequest::default()
        .model("agent-name")
        .agent("agent-name");
    request.background = Some(false);

    let prepared = prepared_config(&request, &lookup);

    assert_eq!(prepared.prepared.routed.model, None);
    assert_eq!(prepared.prepared.routed.provider, "gemini");
    assert_eq!(
        lookup.seen()[0].provider,
        InteractionsProvider::GoogleAiStudio
    );
    assert_eq!(lookup.seen()[0].model, None);
    assert_eq!(
        prepared.prepared.optional_params.get("background"),
        Some(&JsonValue::Bool(false))
    );
}

#[test]
fn sync_create_calls_native_config_and_returns_response() {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let mut harness = SyncHarness::new();
    let config = Arc::new(Config::default());
    let lookup = Lookup::new(Some(Arc::clone(&config)));
    let serving = native_fixture(INTERACTION_BODY);
    let api_base = format!("http://{}", serving.address);
    harness.set_endpoint(&api_base, "fixture-key");
    let request = native_request();

    let answer = create(
        harness.deps(&context),
        &lookup,
        &Operation::new(),
        String::from("native sync context"),
        &request.request(),
    )
    .expect("the native provider returns a response");

    assert!(matches!(answer, CreateAnswer::Complete(_)));
    assert_native_request_line(serving);
    assert_eq!(
        lookup.seen()[0].provider,
        InteractionsProvider::GoogleAiStudio
    );
    assert_eq!(lookup.seen()[0].call_state, None);
    assert_native_logging(&harness.logging);
    assert_native_response_seen(&config);
}

#[test]
fn sync_create_returns_a_native_stream() {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let mut harness = SyncHarness::new();
    let config = Arc::new(Config::default());
    let lookup = Lookup::new(Some(Arc::clone(&config)));
    let serving = native_fixture(INTERACTION_BODY);
    let api_base = format!("http://{}", serving.address);
    harness.set_endpoint(&api_base, "fixture-key");
    let mut request = native_request();
    request.stream = Some(true);

    let answer = create(
        harness.deps(&context),
        &lookup,
        &Operation::new(),
        String::from("native sync stream context"),
        &request.request(),
    )
    .expect("the native provider returns a stream");

    let CreateAnswer::Native(stream) = answer else {
        panic!("the native provider returns its own stream");
    };
    assert_eq!(stream.model.as_deref(), Some("gemini-2.5-flash"));
    assert_eq!(stream.status, 200_u16);
    assert_native_request_line(serving);
    assert!(config.calls().is_empty());
}

#[tokio::test]
async fn async_create_calls_native_config_and_returns_response() {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let mut harness = AsyncHarness::new();
    let config = Arc::new(Config::default());
    let lookup = Lookup::new(Some(Arc::clone(&config)));
    let serving = native_fixture(INTERACTION_BODY);
    let api_base = format!("http://{}", serving.address);
    harness.set_endpoint(&api_base, "fixture-key");
    let request = native_request();
    let settings = PollSettings {
        enabled: false,
        ..long_poll_settings()
    };

    let answer = acreate(
        harness.deps(&context, fetch_error(), settings),
        &lookup,
        &Operation::new(),
        String::from("native async context"),
        &request.request(),
    )
    .await
    .expect("the native provider returns an async response");

    assert!(matches!(answer, CreateAnswer::Complete(_)));
    assert_native_request_line(serving);
    assert_eq!(
        lookup.seen()[0].provider,
        InteractionsProvider::GoogleAiStudio
    );
    assert_async_native_logging(&harness);
    assert_native_response_seen(&config);
}

#[tokio::test]
async fn async_create_returns_a_native_stream() {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let mut harness = AsyncHarness::new();
    let config = Arc::new(Config::default());
    let lookup = Lookup::new(Some(Arc::clone(&config)));
    let serving = native_fixture(INTERACTION_BODY);
    let api_base = format!("http://{}", serving.address);
    harness.set_endpoint(&api_base, "fixture-key");
    let mut request = native_request();
    request.stream = Some(true);
    let settings = PollSettings {
        enabled: false,
        ..long_poll_settings()
    };

    let answer = acreate(
        harness.deps(&context, fetch_error(), settings),
        &lookup,
        &Operation::new(),
        String::from("native async stream context"),
        &request.request(),
    )
    .await
    .expect("the native provider returns an async stream");

    let CreateAnswer::Native(stream) = answer else {
        panic!("the native provider returns its own stream");
    };
    assert_eq!(stream.model.as_deref(), Some("gemini-2.5-flash"));
    assert_native_request_line(serving);
    assert!(config.calls().is_empty());
}

#[tokio::test]
async fn async_create_schedules_polling_for_a_pollable_response() {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let mut harness = AsyncHarness::new();
    let lookup = Lookup::new(None);
    let operation = Operation::new().with_async(Plan::Complete(RESPONSES_POLLABLE_BODY));
    let settings = short_poll_settings();
    attach_reservation(&harness);
    harness.set_endpoint("https://poll.example", "poll-key");
    let request = pollable_request();

    let answer = acreate(
        harness.deps(&context, fetch_terminal(), settings),
        &lookup,
        &operation,
        String::from("poll context"),
        &request.request(),
    )
    .await
    .expect("the async bridge returns a pollable response");

    let CreateAnswer::Complete(response) = answer else {
        panic!("the async create returns a complete response");
    };
    assert_eq!(response.id.as_deref(), Some("resp_poll"));
    assert_eq!(response.status.as_deref(), Some("in_progress"));
    assert_pollable_operation(&operation);
    assert_async_poll(&harness, &harness.release.notify).await;
}

fn interaction_with_status(status: &str) -> InteractionsApiResponse {
    let body = format!(r#"{{"id":"poll_1","status":"{status}"}}"#);
    serde_json::from_str(&body).expect("the interaction parses")
}

#[tokio::test]
async fn schedule_reports_whether_it_registered_a_poll() {
    let mut harness = AsyncHarness::new();
    let logging = Arc::clone(&harness.logging);
    let callbacks = Arc::clone(&harness.callbacks);
    let endpoint = InteractionEndpoint::default();
    let mut polling = PollingDeps {
        registry: &mut harness.registry,
        fetch: fetch_terminal(),
        settings: long_poll_settings(),
    };
    let registered = schedule(
        &mut polling,
        PollSchedule {
            logging: &logging,
            callbacks: &callbacks,
            release: harness.release.clone(),
            provider: "openai",
            endpoint: &endpoint,
        },
        &interaction_with_status("in_progress"),
    );
    assert!(registered);
    yield_now().await;
    let disabled = schedule(
        &mut polling,
        PollSchedule {
            logging: &logging,
            callbacks: &callbacks,
            release: harness.release.clone(),
            provider: "openai",
            endpoint: &endpoint,
        },
        &interaction_with_status("completed"),
    );
    assert!(!disabled);
}

#[test]
fn sync_create_wraps_responses_operation_failures() {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let mut harness = SyncHarness::new();
    let lookup = Lookup::new(None);
    let operation = Operation::new().with_sync(Plan::Fail("invalid_request_error: refused"));
    let request = rich_bridge_request();

    let result = create(
        harness.deps(&context),
        &lookup,
        &operation,
        String::from("error context"),
        &request.request(),
    );

    let Err(failure) = result else {
        panic!("the operation error is wrapped");
    };
    assert!(matches!(&failure.error, InteractionCreateError::Bridge(_)));
    assert_eq!(failure.model, "gpt-4o");
    assert_eq!(failure.custom_llm_provider, "openai");
    assert!(failure.error.source().is_some());
    assert_bridge_bad_request(&failure.class);
    assert_bridge_completion_kwargs(&failure.completion_kwargs);
}

#[test]
fn sync_bridge_forwards_optional_params_and_extras() {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let mut harness = SyncHarness::new();
    let lookup = Lookup::new(None);
    let operation = Operation::new();
    let request = rich_bridge_request();

    create(
        harness.deps(&context),
        &lookup,
        &operation,
        String::from("forward context"),
        &request.request(),
    )
    .expect("the bridge returns a response");

    let calls = operation.calls();
    assert_eq!(calls.len(), 1);
    let recorded = &calls[0].request;
    assert_eq!(recorded.model, "gpt-4o");
    assert_eq!(recorded.input, Some(JsonValue::Text(String::from("hello"))));
    assert_eq!(recorded.instructions.as_deref(), Some("be brief"));
    let expected_tool = JsonValue::Object(IndexMap::from([(
        String::from("type"),
        JsonValue::Text(String::from("google_search")),
    )]));
    assert_eq!(recorded.tools, Some(JsonValue::Array(vec![expected_tool])));
    assert_eq!(
        recorded.temperature,
        Some(Number::from_f64(0.5_f64).expect("a finite temperature"))
    );
    assert_eq!(
        recorded.top_p,
        Some(Number::from_f64(0.9_f64).expect("a finite top_p"))
    );
    assert_eq!(recorded.max_output_tokens, Some(64_i64));
    assert!(matches!(&recorded.metadata, Some(JsonValue::Object(_))));
    assert_eq!(recorded.user.as_deref(), Some("u1"));
}

#[test]
fn create_rejects_wrongly_typed_routing_credentials() {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let mut harness = SyncHarness::new();
    let lookup = Lookup::new(None);
    let operation = Operation::new();
    let request = FixtureRequest::default()
        .model("openai/gpt-4o")
        .provider("openai")
        .kwarg("api_base", Json::Bool(true));

    let result = create(
        harness.deps(&context),
        &lookup,
        &operation,
        String::from("bad routing context"),
        &request.request(),
    );

    let Err(failure) = result else {
        panic!("a non-text API base is rejected");
    };
    assert!(matches!(failure.error, InteractionCreateError::Client(_)));
    let ErrorClass::BadRequest(details) = &failure.class else {
        panic!("a non-text API base is a bad request");
    };
    assert_eq!(details.message, "litellm_params.api_base must be a string");
    assert_eq!(details.body_param.as_deref(), Some("api_base"));
}

#[test]
fn agent_with_a_different_model_keeps_the_model() {
    let lookup = Lookup::new(None);
    let request = FixtureRequest::default()
        .model("gemini-2.5-flash")
        .agent("agent-name")
        .provider("gemini");

    let prepared = prepared_config(&request, &lookup);

    assert_eq!(
        prepared.prepared.routed.model.as_deref(),
        Some("gemini-2.5-flash")
    );
    assert_eq!(prepared.prepared.routed.provider, "gemini");
}

#[rstest]
#[case::named(Some("vertex_ai"), None, "vertex_ai")]
#[case::from_kwargs(None, Some("vertex_ai"), "vertex_ai")]
#[case::empty_named(Some(""), None, "gemini")]
#[case::empty_from_kwargs(None, Some(""), "gemini")]
fn agent_without_a_model_routes_to_the_requested_provider(
    #[case] named: Option<&str>,
    #[case] from_kwargs: Option<&str>,
    #[case] expected: &str,
) {
    let mut request = FixtureRequest::default().agent("agent-name");
    if let Some(provider) = named {
        request = request.provider(provider);
    }
    if let Some(provider) = from_kwargs {
        request = request.kwarg("custom_llm_provider", text(provider));
    }

    let prepared = prepared_config(&request, &Lookup::new(None));

    assert_eq!(prepared.prepared.routed.model, None);
    assert_eq!(prepared.prepared.routed.provider, expected);
}

#[test]
fn prepare_carries_kwargs_into_the_failure_context_and_the_bridge_extras() {
    let request = FixtureRequest::default()
        .agent("agent-name")
        .kwarg("tag", text("x"))
        .kwarg("flags", Json::List(vec![Json::Bool(true)]));

    let prepared = prepared_config(&request, &Lookup::new(None)).prepared;

    let flags = JsonValue::Array(vec![JsonValue::Bool(true)]);
    assert_eq!(
        prepared.failure.completion_kwargs.get("tag"),
        Some(&JsonValue::Text(String::from("x")))
    );
    assert_eq!(
        prepared.failure.completion_kwargs.get("flags"),
        Some(&flags)
    );
    assert_eq!(
        prepared.failure.completion_kwargs.get("kwargs"),
        Some(&JsonValue::Object(IndexMap::from([
            (String::from("tag"), JsonValue::Text(String::from("x"))),
            (String::from("flags"), flags.clone()),
        ])))
    );
    assert_eq!(prepared.failure.extra_kwargs.get("flags"), Some(&flags));
}

#[rstest]
#[case::nan(f64::NAN, None, true)]
#[case::negative(-1.0_f64, None, true)]
#[case::explicit_timeout_skips_the_check(f64::NAN, Some(Duration::from_secs(3)), false)]
fn native_create_refuses_an_unusable_request_timeout(
    #[case] seconds: f64,
    #[case] timeout: Option<Duration>,
    #[case] refused: bool,
) {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let mut harness = SyncHarness::new();
    harness.set_endpoint("http://127.0.0.1:1", "fixture-key");
    let lookup = Lookup::new(Some(Arc::new(Config::default())));
    let mut request = FixtureRequest::default()
        .model("gemini-2.5-flash")
        .provider("gemini")
        .request_timeout(seconds);
    request.timeout = timeout;

    let result = create(
        harness.deps(&context),
        &lookup,
        &Operation::new(),
        String::from("timeout context"),
        &request.request(),
    );

    let Err(failure) = result else {
        panic!("the unreachable native server cannot answer");
    };
    assert_eq!(
        matches!(failure.error, InteractionCreateError::Timeout { .. }),
        refused
    );
}

#[rstest]
#[case::google(InteractionsProvider::GoogleAiStudio, "gemini", ProviderId::Gemini)]
#[case::google_ignores_the_name(
    InteractionsProvider::GoogleAiStudio,
    "vertex_ai_beta",
    ProviderId::Gemini
)]
#[case::vertex(InteractionsProvider::VertexAi, "vertex_ai", ProviderId::VertexAi)]
#[case::vertex_beta(
    InteractionsProvider::VertexAi,
    "vertex_ai_beta",
    ProviderId::VertexAiBeta
)]
fn native_provider_id_follows_the_selected_kind(
    #[case] kind: InteractionsProvider,
    #[case] name: &str,
    #[case] expected: ProviderId,
) {
    assert_eq!(provider_id(kind, name), expected);
}

#[rstest]
#[case::gemini_with_model(InteractionsProvider::GoogleAiStudio, Some("gemini-2.5-flash"), false)]
#[case::gemini_without_model(InteractionsProvider::GoogleAiStudio, None, false)]
#[case::vertex_with_gemini_model(InteractionsProvider::VertexAi, Some("gemini-2.5-flash"), true)]
#[case::vertex_without_model(InteractionsProvider::VertexAi, None, true)]
fn config_pair_lookup_answers_by_provider(
    #[case] provider: InteractionsProvider,
    #[case] model: Option<&str>,
    #[case] vertex: bool,
) {
    let studio = Arc::new(Config::default());
    let vertex_fixture = Arc::new(Config::default());
    let configs = InteractionConfigs {
        studio: Arc::clone(&studio),
        vertex: Arc::clone(&vertex_fixture),
    };
    let call_state = CallState {
        id: Uuid::nil(),
        deadline: None,
        parent_id: None,
        billing: BillingPolicy::Include,
        privacy: false,
        phase: Phase::Request,
        billing_time: SystemTime::UNIX_EPOCH,
    };
    let chosen = configs
        .config_for_call(provider, model, Some(call_state))
        .expect("every interactions provider has a config");
    let expected = if vertex { &vertex_fixture } else { &studio };
    assert!(Arc::ptr_eq(&chosen, expected));
}

#[test]
fn config_pair_create_picks_by_provider() {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let mut harness = SyncHarness::new();
    let studio = Arc::new(Config::default());
    let vertex = Arc::new(Config::default());
    let configs = InteractionConfigs {
        studio: Arc::clone(&studio),
        vertex: Arc::clone(&vertex),
    };
    let serving = native_fixture(INTERACTION_BODY);
    let api_base = format!("http://{}", serving.address);
    harness.set_endpoint(&api_base, "fixture-key");
    let mut request = FixtureRequest::default().model("vertex_ai/gemini-2.5-flash");
    request.background = Some(false);

    let answer = create(
        harness.deps(&context),
        &configs,
        &Operation::new(),
        String::from("pair context"),
        &request.request(),
    )
    .expect("the vertex config returns a response");

    assert!(matches!(answer, CreateAnswer::Complete(_)));
    assert_native_request_line(serving);
    assert!(studio.environments().is_empty());
    assert!(studio.calls().is_empty());
    assert_eq!(vertex.environments().len(), 1);
    assert_native_response_seen(&vertex);
}
