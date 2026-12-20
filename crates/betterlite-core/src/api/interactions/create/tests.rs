#![cfg(test)]

mod fakes;
mod support;

use std::error::Error as _;
use std::io::Write;
use std::net::TcpListener;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rstest::rstest;

use super::native::provider_id;
use super::prepare::{PreparedConfig, prepare};
use super::{CreateAnswer, InteractionCreateError, acreate, create};
use crate::api::interactions::create::tests::fakes::Operation;
use crate::api::interactions::create::tests::support::{
    AsyncHarness, Config, FixtureRequest, INTERACTION_BODY, Lookup, Plan, ResolutionFixture,
    SyncHarness, fetch_error, fetch_terminal, long_poll_settings, reservation_kwargs, text,
};
use crate::api::interactions::utils::selection::InteractionsProvider;
use betterlite_error::error::ErrorClass;
use betterlite_interactions::poll_settings::PollSettings;
use betterlite_interactions::types::interaction::InteractionInput;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use indexmap::IndexMap;

fn prepared_config(request: &FixtureRequest, lookup: &Lookup) -> PreparedConfig<Config> {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).expect("the redactor builds");
    prepare::<Lookup, fakes::OperationError>(&request.request(), lookup, &context, &redactor)
        .expect("the request prepares")
}

fn native_server(body: &'static str) -> (String, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("the test server binds");
    let address = listener.local_addr().expect("the listener has an address");
    let handle = thread::spawn(move || {
        let Ok((mut stream, _)) = listener.accept() else {
            return;
        };
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream
            .write_all(response.as_bytes())
            .expect("the response is written");
    });
    (format!("http://{address}"), handle)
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
    let mut request = FixtureRequest::default()
        .model("openai/gpt-4o")
        .provider("openai")
        .kwarg(
            "litellm_metadata",
            Json::Object(IndexMap::from([(String::from("trace"), text("t1"))])),
        );
    request.stream = Some(true);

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
    assert_eq!(iterator.state.model, "gpt-4o");
    assert_eq!(
        iterator.state.custom_llm_provider.as_deref(),
        Some("openai")
    );
    assert_eq!(
        iterator.state.litellm_metadata.get("trace"),
        Some(&JsonValue::Text(String::from("t1")))
    );
}

#[test]
fn matching_agent_model_is_cleared_before_native_config_lookup() {
    let config = Arc::new(Config::new());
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
    let config = Arc::new(Config::new());
    let lookup = Lookup::new(Some(Arc::clone(&config)));
    let (api_base, server) = native_server(INTERACTION_BODY);
    let mut request = FixtureRequest::default()
        .model("gemini-2.5-flash")
        .provider("gemini")
        .kwarg("api_base", text(&api_base));
    request.background = Some(false);

    let answer = create(
        harness.deps(&context),
        &lookup,
        &Operation::new(),
        String::from("native sync context"),
        &request.request(),
    )
    .expect("the native provider returns a response");

    assert!(matches!(answer, CreateAnswer::Complete(_)));
    server.join().expect("the native response server exits");
    assert_eq!(
        lookup.seen()[0].provider,
        InteractionsProvider::GoogleAiStudio
    );
    assert_eq!(harness.logging.model, "gemini-2.5-flash");
    assert_eq!(
        harness.logging.custom_llm_provider.as_deref(),
        Some("gemini")
    );
    assert!(matches!(
        harness.logging.optional_params.get("background"),
        Some(Json::Bool(false))
    ));
    assert!(
        config
            .calls()
            .iter()
            .any(|call| matches!(call, support::Seen::Response { status: 200, .. }))
    );
}

#[tokio::test]
async fn async_create_calls_native_config_and_returns_response() {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let mut harness = AsyncHarness::new();
    let config = Arc::new(Config::new());
    let lookup = Lookup::new(Some(Arc::clone(&config)));
    let (api_base, server) = native_server(INTERACTION_BODY);
    let request = FixtureRequest::default()
        .model("gemini-2.5-flash")
        .provider("gemini")
        .kwarg("api_base", text(&api_base));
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
    server.join().expect("the native response server exits");
    assert_eq!(
        lookup.seen()[0].provider,
        InteractionsProvider::GoogleAiStudio
    );
    assert!(
        config
            .calls()
            .iter()
            .any(|call| matches!(call, support::Seen::Response { status: 200, .. }))
    );
}

#[tokio::test]
async fn async_create_schedules_polling_for_a_pollable_response() {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let mut harness = AsyncHarness::new();
    let lookup = Lookup::new(None);
    let operation = Operation::new().with_async(Plan::Complete(
        crate::api::interactions::create::tests::fakes::RESPONSES_POLLABLE_BODY,
    ));
    let mut settings = long_poll_settings();
    settings.initial_interval = Duration::from_millis(1);
    settings.max_interval = Duration::from_millis(1);
    settings.timeout = Duration::from_secs(1);
    let notify = Arc::clone(&harness.release.notify);
    {
        let mut held = harness
            .logging
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let logging = &mut held.as_mut().expect("the logging state is present").logging;
        logging.model_call_details.insert(
            String::from("litellm_params"),
            Json::Object(reservation_kwargs()),
        );
    }
    let mut request = FixtureRequest::default()
        .model("openai/gpt-4o")
        .provider("openai");
    request.stream = Some(false);
    request.kwargs.insert(
        String::from("api_key"),
        Json::Text(String::from("poll-key")),
    );
    request.kwargs.insert(
        String::from("api_base"),
        Json::Text(String::from("https://poll.example")),
    );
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
    assert_eq!(operation.calls().len(), 1);
    assert_eq!(operation.calls()[0].context, "poll context");
    assert!(operation.calls()[0].asynchronous);
    assert_eq!(operation.calls()[0].request.stream, Some(false));
    assert_eq!(
        operation.calls()[0]
            .request
            .passthrough
            .get("custom_llm_provider"),
        Some(&JsonValue::Text(String::from("openai")))
    );
    let poll = harness
        .registry
        .active_poll("resp_poll")
        .expect("the pollable response schedules polling");
    assert_eq!(poll.api_base.as_deref(), Some("https://poll.example"));
    assert!(poll.api_key.is_some());
    tokio::time::timeout(Duration::from_secs(1), notify.notified())
        .await
        .expect("the poll releases the budget reservation");
    assert_eq!(harness.release.released().len(), 1);
}

#[test]
fn sync_create_wraps_responses_operation_failures() {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let mut harness = SyncHarness::new();
    let lookup = Lookup::new(None);
    let operation = Operation::new().with_sync(Plan::Fail("refused"));
    let mut request = FixtureRequest::default()
        .model("openai/gpt-4o")
        .provider("openai");
    request.input = Some(InteractionInput::Text(String::from("hello")));
    request.background = Some(false);
    request
        .extra_headers
        .insert(String::from("x-test"), String::from("yes"));
    request.extra_body = Some(IndexMap::from([(
        String::from("extra"),
        JsonValue::Text(String::from("body")),
    )]));
    request.timeout = Some(Duration::from_secs(3));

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
    let ErrorClass::BadRequest(details) = &failure.class else {
        panic!("the operation error becomes a bad request");
    };
    assert!(details.message.contains("refused"));
    assert_eq!(
        failure.completion_kwargs.get("input"),
        Some(&JsonValue::Text(String::from("hello")))
    );
    assert_eq!(
        failure.completion_kwargs.get("background"),
        Some(&JsonValue::Bool(false))
    );
    assert_eq!(
        failure.completion_kwargs.get("extra_body"),
        Some(&JsonValue::Object(IndexMap::from([(
            String::from("extra"),
            JsonValue::Text(String::from("body")),
        )])))
    );
    assert!(matches!(
        failure.completion_kwargs.get("timeout"),
        Some(JsonValue::Number(_))
    ));
    let Some(JsonValue::Object(headers)) = failure.completion_kwargs.get("extra_headers") else {
        panic!("the error context preserves extra headers");
    };
    assert_eq!(
        headers.get("x-test"),
        Some(&JsonValue::Text(String::from("yes")))
    );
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
#[case::named(Some("vertex_ai"), None)]
#[case::from_kwargs(None, Some("vertex_ai"))]
fn agent_without_a_model_routes_to_the_requested_provider(
    #[case] named: Option<&str>,
    #[case] from_kwargs: Option<&str>,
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
    assert_eq!(prepared.prepared.routed.provider, "vertex_ai");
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
    let lookup = Lookup::new(Some(Arc::new(Config::new())));
    let mut request = FixtureRequest::default()
        .model("gemini-2.5-flash")
        .provider("gemini")
        .kwarg("api_base", text("http://127.0.0.1:1"))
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
