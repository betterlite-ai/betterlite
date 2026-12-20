use std::sync::Arc;
use std::time::{Duration, SystemTime};

use betterlite_context::call_context::{BillingPolicy, CallContext, CallInputs, CallState, Phase};
use betterlite_error::error::ErrorClass;
use betterlite_interactions::poll_settings::PollSettings;
use betterlite_models::decisions::Json;
use uuid::Uuid;

use crate::api::interactions::create::error::InteractionCreateError;
use crate::api::interactions::create::request::{
    InteractionCallContext, InteractionCreateInput, InteractionInputItem, InteractionStep,
    InteractionStepContent, InteractionStepKind,
};
use crate::api::interactions::create::tests::fakes::{
    CallContextOperation, Operation, PinnedOperation,
};
use crate::api::interactions::create::tests::support::{
    AsyncHarness, Config, FixtureRequest, INTERACTION_BODY, Lookup, ResolutionFixture, SyncHarness,
    fetch_error, long_poll_settings, text,
};
use crate::api::interactions::create::{CreateAnswer, acreate, create};

fn two_item_input() -> InteractionCreateInput {
    InteractionCreateInput::List(vec![
        InteractionInputItem::Step(InteractionStep {
            kind: InteractionStepKind::UserInput,
            content: Some(InteractionStepContent::Text(String::from("one"))),
        }),
        InteractionInputItem::Step(InteractionStep {
            kind: InteractionStepKind::ModelOutput,
            content: Some(InteractionStepContent::Text(String::from("two"))),
        }),
    ])
}

fn assert_limit_rejected(class: &ErrorClass, status: u16, code: &str) {
    let ErrorClass::Api(details) = class else {
        panic!("the limit failure is an API error");
    };
    assert_eq!(details.status, status);
    assert_eq!(details.context.body_code.as_deref(), Some(code));
}

#[test]
fn interaction_call_contexts_preserve_caller_state() {
    assert_eq!(().call_state(), None);
    assert_eq!(String::from("context").call_state(), None);
    let billing_time = SystemTime::now();
    let deadline = billing_time + Duration::from_secs(60);
    let state = CallState {
        id: Uuid::from_u128(42_u128),
        deadline: Some(deadline),
        parent_id: None,
        billing: BillingPolicy::Include,
        privacy: true,
        phase: Phase::Request,
        billing_time,
    };
    assert_eq!(state.call_state(), Some(state));
    let context: CallContext<'static> = CallContext::start(CallInputs {
        now: move || billing_time,
        id: || Uuid::from_u128(42_u128),
        deadline: Some(deadline),
        privacy: true,
    });

    assert_eq!(context.call_state(), Some(state));
}

#[test]
fn request_json_limit_counts_flags_and_timeout() {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let mut harness = SyncHarness::new();
    let lookup = Lookup::new(None);
    let operation = Operation::new();
    let mut request = FixtureRequest::default().model("openai/gpt-4o");
    request.stream = Some(true);
    request.store = Some(false);
    request.background = Some(true);
    request.timeout = Some(Duration::from_secs(3_u64));
    harness.limits.max_json_bytes = 35_usize;

    create(
        harness.deps(&context),
        &lookup,
        &operation,
        String::from("exact flags"),
        &request.request(),
    )
    .expect("the exact payload size is accepted");
    assert_eq!(operation.calls().len(), 1_usize);

    harness.limits.max_json_bytes = 34_usize;
    let Err(failure) = create(
        harness.deps(&context),
        &lookup,
        &operation,
        String::from("one byte over"),
        &request.request(),
    ) else {
        panic!("one byte over the limit is rejected");
    };

    assert_limit_rejected(&failure.class, 413_u16, "request_too_large");
    assert_eq!(operation.calls().len(), 1_usize);
}

#[test]
fn request_collection_limit_counts_input_items_and_kwargs() {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let mut harness = SyncHarness::new();
    let lookup = Lookup::new(None);
    let operation = Operation::new();
    let model_only = FixtureRequest::default().model("openai/gpt-4o");
    harness.limits.max_items = 0_usize;

    create(
        harness.deps(&context),
        &lookup,
        &operation,
        String::from("no items"),
        &model_only.request(),
    )
    .expect("an empty collection fits a zero item limit");
    assert_eq!(operation.calls().len(), 1_usize);

    let keyed = FixtureRequest::default()
        .model("openai/gpt-4o")
        .kwarg("one", text("a"))
        .kwarg("two", text("b"));
    harness.limits.max_items = 1_usize;
    let Err(failure) = create(
        harness.deps(&context),
        &lookup,
        &operation,
        String::from("two kwargs"),
        &keyed.request(),
    ) else {
        panic!("two kwargs exceed a one item limit");
    };

    assert_limit_rejected(&failure.class, 400_u16, "too_many_items");
    assert_eq!(operation.calls().len(), 1_usize);

    let input_request = FixtureRequest::default()
        .model("openai/gpt-4o")
        .input(two_item_input());
    harness.limits.max_items = 2_usize;
    create(
        harness.deps(&context),
        &lookup,
        &operation,
        String::from("two input items"),
        &input_request.request(),
    )
    .expect("two input items fit a two item limit");
    assert_eq!(operation.calls().len(), 2_usize);

    harness.limits.max_items = 1_usize;
    let Err(failure) = create(
        harness.deps(&context),
        &lookup,
        &operation,
        String::from("too many input items"),
        &input_request.request(),
    ) else {
        panic!("two input items exceed a one item limit");
    };

    assert_limit_rejected(&failure.class, 400_u16, "too_many_items");
    assert_eq!(operation.calls().len(), 2_usize);
}

#[test]
fn duplicate_extra_headers_argument_is_rejected() {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let mut harness = SyncHarness::new();
    let lookup = Lookup::new(None);
    let operation = Operation::new();
    let mut request = FixtureRequest::default()
        .model("openai/gpt-4o")
        .provider("openai")
        .kwarg("extra_headers", text("conflict"));
    request
        .extra_headers
        .insert(String::from("x-test"), String::from("yes"));

    let Err(failure) = create(
        harness.deps(&context),
        &lookup,
        &operation,
        String::from("duplicate headers"),
        &request.request(),
    ) else {
        panic!("the duplicate headers argument is rejected");
    };

    assert!(matches!(
        &failure.error,
        InteractionCreateError::DuplicateArgument { field } if *field == "extra_headers"
    ));
    let ErrorClass::BadRequest(details) = &failure.class else {
        panic!("a duplicate argument is a bad request");
    };
    assert_eq!(details.body_param.as_deref(), Some("extra_headers"));
    assert!(operation.calls().is_empty());
}

#[test]
fn optional_parameter_shape_errors_are_bad_requests() {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let mut harness = SyncHarness::new();
    let lookup = Lookup::new(None);
    let operation = Operation::new();
    let request = FixtureRequest::default()
        .model("openai/gpt-4o")
        .provider("openai")
        .kwarg("additional_drop_params", Json::Bool(true));

    let Err(failure) = create(
        harness.deps(&context),
        &lookup,
        &operation,
        String::from("optional shape"),
        &request.request(),
    ) else {
        panic!("the malformed optional parameter is rejected");
    };

    assert!(matches!(
        &failure.error,
        InteractionCreateError::OptionalParams(_)
    ));
    let ErrorClass::BadRequest(details) = &failure.class else {
        panic!("a malformed optional parameter is a bad request");
    };
    assert_eq!(details.status.0, 400_u16);
    assert_eq!(details.message, "additional_drop_params must be a list");
    assert_eq!(
        details.body_param.as_deref(),
        Some("additional_drop_params")
    );
    assert_eq!(details.provider.as_deref(), Some("openai"));
    assert!(operation.calls().is_empty());
}

#[test]
fn native_non_timeout_transport_failure_is_connection_error() {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let mut harness = SyncHarness::new();
    harness.set_endpoint("http://127.0.0.1:1", "fixture-key");
    let lookup = Lookup::new(Some(Arc::new(Config::default())));
    let operation = Operation::new();
    let request = FixtureRequest::default()
        .model("gemini-2.5-flash")
        .provider("gemini");

    let Err(failure) = create(
        harness.deps(&context),
        &lookup,
        &operation,
        String::from("transport failure"),
        &request.request(),
    ) else {
        panic!("the unreachable native endpoint fails");
    };

    assert!(matches!(&failure.error, InteractionCreateError::Native(_)));
    let ErrorClass::ApiConnection(details) = &failure.class else {
        panic!("a non-timeout transport failure is an API connection error");
    };
    assert_eq!(details.model.as_deref(), Some("gemini-2.5-flash"));
    assert_eq!(details.provider.as_deref(), Some("gemini"));
    assert!(!details.message.is_empty());
    assert!(operation.calls().is_empty());
}

#[test]
fn native_dispatch_accepts_a_future_call_deadline() {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let mut harness = SyncHarness::new();
    let serving = super::native_fixture(INTERACTION_BODY);
    let api_base = format!("http://{}", serving.address);
    harness.set_endpoint(&api_base, "fixture-key");
    let config = Arc::new(Config::default());
    let lookup = Lookup::new(Some(config));
    let billing_time = SystemTime::now();
    let pinned = CallState {
        id: Uuid::from_u128(43_u128),
        deadline: Some(billing_time + Duration::from_secs(5)),
        parent_id: None,
        billing: BillingPolicy::Include,
        privacy: false,
        phase: Phase::Request,
        billing_time,
    };
    let request = FixtureRequest::default()
        .model("gemini-2.5-flash")
        .provider("gemini");

    let answer = create(
        harness.deps(&context),
        &lookup,
        &PinnedOperation::new(),
        pinned,
        &request.request(),
    )
    .expect("a future deadline allows the native response");

    assert!(matches!(answer, CreateAnswer::Complete(_)));
    let seen = lookup.seen();
    assert_eq!(seen.len(), 1_usize);
    assert_eq!(seen[0].call_state, Some(pinned));
    super::assert_native_request_line(serving);
}

#[tokio::test]
async fn native_async_dispatch_propagates_call_context_state() {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let mut harness = AsyncHarness::new();
    let serving = super::native_fixture(INTERACTION_BODY);
    let api_base = format!("http://{}", serving.address);
    harness.set_endpoint(&api_base, "fixture-key");
    let config = Arc::new(Config::default());
    let lookup = Lookup::new(Some(Arc::clone(&config)));
    let operation = CallContextOperation::new();
    let billing_time = SystemTime::now();
    let deadline = billing_time + Duration::from_secs(5);
    let call_context: CallContext<'static> = CallContext::start(CallInputs {
        now: move || billing_time,
        id: || Uuid::from_u128(44_u128),
        deadline: Some(deadline),
        privacy: true,
    });
    let expected = *call_context.view().state;
    let request = FixtureRequest::default()
        .model("gemini-2.5-flash")
        .provider("gemini");
    let settings = PollSettings {
        enabled: false,
        ..long_poll_settings()
    };

    let answer = acreate(
        harness.deps(&context, fetch_error(), settings),
        &lookup,
        &operation,
        call_context,
        &request.request(),
    )
    .await
    .expect("the async native call returns a response");

    assert!(matches!(answer, CreateAnswer::Complete(_)));
    let seen = lookup.seen();
    assert_eq!(seen.len(), 1_usize);
    assert_eq!(seen[0].call_state, Some(expected));
    super::assert_native_response_seen(&config);
    super::assert_native_request_line(serving);
}
