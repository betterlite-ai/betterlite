use betterlite_interactions::poll_settings::PollSettings;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::controls::json_value::JsonValue;
use rstest::rstest;

use crate::api::interactions::create::tests::fakes::{Operation, Plan};
use crate::api::interactions::create::tests::streaming_bridge_request;
use crate::api::interactions::create::tests::support::{
    AsyncHarness, FixtureRequest, Lookup, ResolutionFixture, SyncHarness, fetch_error,
    long_poll_settings,
};
use crate::api::interactions::create::{CreateAnswer, acreate, create};
use crate::api::interactions::utils::selection::InteractionsProvider;

fn assert_bridge_logging_untouched(logging: &LoggingState) {
    assert!(logging.model.is_empty());
    assert!(logging.custom_llm_provider.is_none());
    assert!(logging.optional_params.is_empty());
}

fn assert_bridge_routing(
    operation: &Operation,
    lookup: &Lookup,
    expected_model: &str,
    expected_provider: &str,
    expected_lookups: usize,
) {
    let calls = operation.calls();
    assert_eq!(calls.len(), 1_usize);
    assert_eq!(calls[0].request.model, expected_model);
    assert_eq!(
        calls[0].request.passthrough.get("custom_llm_provider"),
        Some(&JsonValue::Text(String::from(expected_provider)))
    );
    let seen = lookup.seen();
    assert_eq!(seen.len(), expected_lookups);
    if let Some(first) = seen.first() {
        assert_eq!(first.provider, InteractionsProvider::GoogleAiStudio);
        assert_eq!(first.model.as_deref(), Some(expected_model));
    }
}

#[rstest]
#[case::prefixed_model("openai/gpt-4o", None, "gpt-4o", "openai", 0_usize)]
// get_llm_provider prefixes a declared provider it doesn't list and returns the prefixed model
#[case::explicit_responses(
    "custom-model",
    Some("litellm_responses"),
    "litellm_responses/custom-model",
    "litellm_responses",
    0_usize
)]
#[case::unsupported_config_lookup(
    "gemini-2.5-flash",
    Some("gemini"),
    "gemini-2.5-flash",
    "gemini",
    1_usize
)]
fn public_create_routes_bridge_cases(
    #[case] model: &str,
    #[case] provider: Option<&str>,
    #[case] expected_model: &str,
    #[case] expected_provider: &str,
    #[case] expected_lookups: usize,
) {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let mut harness = SyncHarness::new();
    let lookup = Lookup::new(None);
    let operation = Operation::new();
    let mut request = FixtureRequest::default().model(model);
    if let Some(named) = provider {
        request = request.provider(named);
    }

    let answer = create(
        harness.deps(&context),
        &lookup,
        &operation,
        String::from("routing context"),
        &request.request(),
    )
    .expect("the bridge returns a response");

    let CreateAnswer::Complete(_) = answer else {
        panic!("the bridge returns a complete response");
    };
    assert_bridge_routing(
        &operation,
        &lookup,
        expected_model,
        expected_provider,
        expected_lookups,
    );
    assert_bridge_logging_untouched(&harness.logging);
}

#[tokio::test]
async fn async_create_pre_resolves_openrouter_and_keeps_native_model_id() {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let mut harness = AsyncHarness::new();
    let lookup = Lookup::new(None);
    let operation = Operation::new();
    let request = FixtureRequest::default().model("openrouter/auto");
    let settings = PollSettings {
        enabled: false,
        ..long_poll_settings()
    };

    let answer = acreate(
        harness.deps(&context, fetch_error(), settings),
        &lookup,
        &operation,
        String::from("openrouter context"),
        &request.request(),
    )
    .await
    .expect("the bridge returns a response");

    assert!(matches!(answer, CreateAnswer::Complete(_)));
    assert!(lookup.seen().is_empty());
    let calls = operation.calls();
    assert_eq!(calls.len(), 1_usize);
    assert!(calls[0].asynchronous);
    assert_eq!(calls[0].request.model, "openrouter/auto");
    assert_eq!(
        calls[0].request.passthrough.get("custom_llm_provider"),
        Some(&JsonValue::Text(String::from("openrouter")))
    );
}

const fn disabled_polling() -> PollSettings {
    let mut settings = long_poll_settings();
    settings.enabled = false;
    settings
}

#[tokio::test]
async fn async_create_returns_a_responses_stream() {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let mut harness = AsyncHarness::new();
    let lookup = Lookup::new(None);
    let operation = Operation::new().with_async(Plan::Stream);
    let request = streaming_bridge_request();
    let settings = disabled_polling();

    let answer = acreate(
        harness.deps(&context, fetch_error(), settings),
        &lookup,
        &operation,
        String::from("stream context"),
        &request.request(),
    )
    .await
    .expect("the bridge returns a stream");

    let CreateAnswer::Bridge(mut iterator) = answer else {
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
    assert_eq!(calls.len(), 1_usize);
    assert!(calls[0].asynchronous);
    assert_eq!(calls[0].request.stream, Some(true));
    assert_eq!(
        calls[0].request.passthrough.get("custom_llm_provider"),
        Some(&JsonValue::Text(String::from("openai")))
    );
    assert!(iterator.next_event().await.is_none());
}

fn assert_bridge_endpoint(operation: &Operation, asynchronous: bool) {
    let calls = operation.calls();
    assert_eq!(calls.len(), 1_usize);
    assert_eq!(calls[0].asynchronous, asynchronous);
    assert_eq!(
        calls[0].request.passthrough.get("api_base"),
        Some(&JsonValue::Text(String::from(
            "http://127.0.0.1:9/configured"
        )))
    );
    assert_eq!(calls[0].request.api_key.as_deref(), Some("configured-key"));
    assert!(!calls[0].request.passthrough.contains_key("api_key"));
}

#[test]
fn sync_bridge_receives_the_configured_endpoint() {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let mut harness = SyncHarness::new();
    harness.set_endpoint("http://127.0.0.1:9/configured", "configured-key");
    let lookup = Lookup::new(None);
    let operation = Operation::new();
    let request = FixtureRequest::default().model("openai/gpt-4o");

    create(
        harness.deps(&context),
        &lookup,
        &operation,
        String::from("sync endpoint context"),
        &request.request(),
    )
    .expect("the bridge returns a response");

    assert_bridge_endpoint(&operation, false);
}

#[tokio::test]
async fn async_bridge_receives_the_configured_endpoint() {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let mut harness = AsyncHarness::new();
    harness.set_endpoint("http://127.0.0.1:9/configured", "configured-key");
    let lookup = Lookup::new(None);
    let operation = Operation::new();
    let request = FixtureRequest::default().model("openai/gpt-4o");

    acreate(
        harness.deps(&context, fetch_error(), disabled_polling()),
        &lookup,
        &operation,
        String::from("async endpoint context"),
        &request.request(),
    )
    .await
    .expect("the bridge returns a response");

    assert_bridge_endpoint(&operation, true);
}
