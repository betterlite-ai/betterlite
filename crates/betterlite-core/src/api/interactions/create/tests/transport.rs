use std::sync::Arc;
use std::time::{Duration, SystemTime};

use betterlite_context::call_context::{BillingPolicy, CallState, Phase};
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::TimeoutStatus;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_interactions::poll_settings::PollSettings;
use secrecy::ExposeSecret as _;
use tokio::time::timeout;
use uuid::Uuid;

use crate::api::interactions::create::error::{InteractionCreateError, InteractionCreateFailure};
use crate::api::interactions::create::tests::fakes::{Operation, OperationError, PinnedOperation};
use crate::api::interactions::create::tests::support::{
    AsyncHarness, Config, FixtureError, FixtureRequest, Lookup, ResolutionFixture, SyncHarness,
    fetch_error, fetch_terminal, long_poll_settings, reservation, reservation_kwargs,
};
use crate::api::interactions::create::{CreateAnswer, acreate, create};

type TestFailure = Box<InteractionCreateFailure<FixtureError, OperationError>>;

const NATIVE_POLL_BODY: &str = r#"{
    "id": "interaction_poll", "object": "interaction", "status": "in_progress",
    "model": "gemini-2.5-flash"
}"#;

fn native_poll_fixture() -> Serving {
    serve(reply("200 OK", &[], NATIVE_POLL_BODY), Duration::ZERO).expect("the poll fixture serves")
}

fn gemini_request() -> FixtureRequest {
    FixtureRequest::default()
        .model("gemini-2.5-flash")
        .provider("gemini")
}

fn native_poll_request() -> FixtureRequest {
    let mut request = gemini_request();
    request.background = Some(true);
    request.kwargs.extend(reservation_kwargs());
    request
}

fn pinned_call_state() -> CallState {
    let billing_time = SystemTime::now();
    CallState {
        id: Uuid::from_u128(42_u128),
        deadline: billing_time.checked_add(Duration::from_millis(150_u64)),
        parent_id: None,
        billing: BillingPolicy::Include,
        privacy: true,
        phase: Phase::Request,
        billing_time,
    }
}

fn assert_pinned_timeout(failure: &TestFailure) {
    assert!(matches!(&failure.error, InteractionCreateError::Native(_)));
    let ErrorClass::Timeout(details) = &failure.class else {
        panic!("the pinned deadline timeout is classified as a timeout");
    };
    assert_eq!(details.original_status, TimeoutStatus(408));
    assert_eq!(failure.class.metadata().status_code, 408_u16);
}

async fn assert_native_poll_registered(harness: &AsyncHarness, api_base: &str) {
    let poll = harness
        .registry
        .active_poll("interaction_poll")
        .expect("the pollable interaction schedules polling");
    assert_eq!(poll.custom_llm_provider, "gemini");
    assert_eq!(poll.api_base.as_deref(), Some(api_base));
    assert_eq!(
        poll.api_key
            .as_ref()
            .map(|key| key.expose_secret().to_owned()),
        Some(String::from("trusted-key"))
    );
    timeout(Duration::from_secs(1), harness.release.notify.notified())
        .await
        .expect("the poll releases the budget reservation");
    assert_eq!(harness.release.released(), vec![reservation()]);
}

#[tokio::test]
async fn native_async_polling_schedules_with_trusted_endpoint_and_reservation() {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let mut harness = AsyncHarness::new();
    let serving = native_poll_fixture();
    let api_base = format!("http://{}", serving.address);
    harness.set_endpoint(&api_base, "trusted-key");
    let config = Arc::new(Config::default());
    let lookup = Lookup::new(Some(Arc::clone(&config)));
    let operation = Operation::new();
    let request = native_poll_request();
    let settings = super::short_poll_settings();

    let answer = acreate(
        harness.deps(&context, fetch_terminal(), settings),
        &lookup,
        &operation,
        String::from("native poll context"),
        &request.request(),
    )
    .await
    .expect("the native provider returns a pollable response");

    let CreateAnswer::Complete(response) = answer else {
        panic!("the native create returns a complete response");
    };
    assert_eq!(response.id.as_deref(), Some("interaction_poll"));
    assert_eq!(response.status.as_deref(), Some("in_progress"));
    assert!(operation.calls().is_empty());
    assert_native_poll_registered(&harness, &api_base).await;
    assert_eq!(config.calls().len(), 1_usize);
    super::assert_native_request_line(serving);
}

#[tokio::test]
async fn native_async_dispatch_observes_the_pinned_call_state_deadline() {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let mut harness = AsyncHarness::new();
    let (serving, api_base) = super::errors::delayed_fixture();
    harness.set_endpoint(&api_base, "fixture-key");
    let config = Arc::new(Config::default());
    let lookup = Lookup::new(Some(config));
    let operation = PinnedOperation::new();
    let pinned = pinned_call_state();
    let request = gemini_request();
    let settings = PollSettings {
        enabled: false,
        ..long_poll_settings()
    };

    let result = acreate(
        harness.deps(&context, fetch_error(), settings),
        &lookup,
        &operation,
        pinned,
        &request.request(),
    )
    .await;

    let Err(failure) = result else {
        panic!("the delayed provider exceeds the pinned deadline");
    };
    assert_pinned_timeout(&failure);
    let seen = lookup.seen();
    assert_eq!(seen.len(), 1_usize);
    assert_eq!(seen[0].call_state, Some(pinned));
    assert_eq!(operation.calls(), 0_usize);
    serving.finish().expect("the delayed fixture exits");
}

#[test]
fn native_sync_dispatch_observes_the_pinned_call_state_deadline() {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let mut harness = SyncHarness::new();
    let (serving, api_base) = super::errors::delayed_fixture();
    harness.set_endpoint(&api_base, "fixture-key");
    let config = Arc::new(Config::default());
    let lookup = Lookup::new(Some(config));
    let operation = PinnedOperation::new();
    let pinned = pinned_call_state();
    let request = gemini_request();

    let result = create(
        harness.deps(&context),
        &lookup,
        &operation,
        pinned,
        &request.request(),
    );

    let Err(failure) = result else {
        panic!("the delayed provider exceeds the pinned deadline");
    };
    assert_pinned_timeout(&failure);
    let seen = lookup.seen();
    assert_eq!(seen.len(), 1_usize);
    assert_eq!(seen[0].call_state, Some(pinned));
    assert_eq!(operation.calls(), 0_usize);
    serving.finish().expect("the delayed fixture exits");
}
