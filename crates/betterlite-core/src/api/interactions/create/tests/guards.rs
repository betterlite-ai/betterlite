use std::sync::Arc;
use std::time::{Duration, SystemTime};

use betterlite_context::call_context::{BillingPolicy, CallContext, CallInputs, CallState, Phase};
use betterlite_error::error::ErrorClass;
use betterlite_http::interactions::base::Params;
use betterlite_interactions::poll_settings::PollSettings;
use betterlite_interactions::types::content::{
    Content, FunctionCallContent, FunctionResultContent, TextContent, ToolResultValue,
};
use betterlite_interactions::types::interaction::{Turn, TurnContent};
use betterlite_interactions::types::json::{Json as InteractionJson, Object as InteractionObject};
use betterlite_interactions::types::tools::{Function, Tool};
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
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

fn expired_call_state(now: SystemTime) -> CallState {
    CallState {
        id: Uuid::from_u128(45_u128),
        deadline: Some(now - Duration::from_secs(50)),
        parent_id: None,
        billing: BillingPolicy::Include,
        privacy: false,
        phase: Phase::Request,
        billing_time: now - Duration::from_secs(100),
    }
}

fn assert_deadline_rejected(class: &ErrorClass) {
    assert!(matches!(class, ErrorClass::Timeout(_)));
    assert_eq!(class.metadata().status_code, 408_u16);
}

#[test]
fn native_sync_dispatch_rejects_a_call_whose_deadline_already_passed() {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let mut harness = SyncHarness::new();
    let now = SystemTime::now();
    harness.clock = Box::new(move || now);
    let config = Arc::new(Config::default());
    let lookup = Lookup::new(Some(Arc::clone(&config)));
    let request = FixtureRequest::default()
        .model("gemini-2.5-flash")
        .provider("gemini");

    let result = create(
        harness.deps(&context),
        &lookup,
        &PinnedOperation::new(),
        expired_call_state(now),
        &request.request(),
    );

    let Err(failure) = result else {
        panic!("an expired deadline never reaches the provider");
    };
    assert!(matches!(
        failure.error,
        InteractionCreateError::DeadlineExceeded
    ));
    assert_deadline_rejected(&failure.class);
    assert!(config.transforms().is_empty());
}

#[tokio::test]
async fn native_async_dispatch_rejects_a_call_whose_deadline_already_passed() {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let mut harness = AsyncHarness::new();
    let now = SystemTime::now();
    harness.clock = Box::new(move || now);
    let config = Arc::new(Config::default());
    let lookup = Lookup::new(Some(Arc::clone(&config)));
    let request = FixtureRequest::default()
        .model("gemini-2.5-flash")
        .provider("gemini");

    let result = acreate(
        harness.deps(&context, fetch_error(), long_poll_settings()),
        &lookup,
        &PinnedOperation::new(),
        expired_call_state(now),
        &request.request(),
    )
    .await;

    let Err(failure) = result else {
        panic!("an expired deadline never reaches the provider");
    };
    assert!(matches!(
        failure.error,
        InteractionCreateError::DeadlineExceeded
    ));
    assert_deadline_rejected(&failure.class);
    assert!(config.transforms().is_empty());
}

fn assert_item_budget(request: &FixtureRequest, exact: usize) {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let mut harness = SyncHarness::new();
    let lookup = Lookup::new(None);
    let operation = Operation::new();
    harness.limits.max_items = exact;

    create(
        harness.deps(&context),
        &lookup,
        &operation,
        String::from("exact nested items"),
        &request.request(),
    )
    .expect("the exact nested item count is accepted");
    assert_eq!(operation.calls().len(), 1_usize);

    harness.limits.max_items = exact.saturating_sub(1);
    let Err(failure) = create(
        harness.deps(&context),
        &lookup,
        &operation,
        String::from("one nested item too many"),
        &request.request(),
    ) else {
        panic!("one nested item over the limit is rejected");
    };
    assert_limit_rejected(&failure.class, 400_u16, "too_many_items");
    assert_eq!(operation.calls().len(), 1_usize);
}

fn text_content() -> Content {
    Content::Text(TextContent {
        text: Some(String::from("part")),
        annotations: None,
    })
}

#[test]
fn request_item_limit_counts_content_inside_a_single_step() {
    let step = InteractionStep {
        kind: InteractionStepKind::UserInput,
        content: Some(InteractionStepContent::ContentList(vec![
            text_content(),
            text_content(),
            text_content(),
        ])),
    };
    let request =
        FixtureRequest::default()
            .model("openai/gpt-4o")
            .input(InteractionCreateInput::List(vec![
                InteractionInputItem::Step(step),
            ]));

    assert_item_budget(&request, 4_usize);
}

#[test]
fn request_item_limit_counts_members_nested_inside_kwargs() {
    let nested = Json::Object(IndexMap::from([(
        String::from("list"),
        Json::List(vec![Json::Bool(true), Json::Bool(false)]),
    )]));
    let request = FixtureRequest::default()
        .model("openai/gpt-4o")
        .kwarg("meta", nested);

    assert_item_budget(&request, 4_usize);
}

#[test]
fn request_item_limit_counts_members_nested_inside_tool_schemas() {
    let deepest = InteractionObject::from([(String::from("deep"), InteractionJson::Null)]);
    let inner =
        InteractionObject::from([(String::from("inner"), InteractionJson::Object(deepest))]);
    let schema = InteractionJson::Object(InteractionObject::from([(
        String::from("outer"),
        InteractionJson::Object(inner),
    )]));
    let tool = Tool::Function(Function {
        name: Some(String::from("lookup")),
        description: None,
        parameters: Some(schema),
    });
    let request = FixtureRequest::default()
        .model("openai/gpt-4o")
        .tools(vec![tool]);

    assert_item_budget(&request, 4_usize);
}

#[test]
fn oversized_model_and_provider_are_not_copied_into_a_limit_failure() {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let mut harness = SyncHarness::new();
    harness.limits.max_json_bytes = 0_usize;
    let lookup = Lookup::new(None);
    let model = "m".repeat(8192);
    let provider = "p".repeat(8192);
    let request = FixtureRequest::default().model(&model).provider(&provider);

    let Err(failure) = create(
        harness.deps(&context),
        &lookup,
        &Operation::new(),
        String::from("oversized identifiers"),
        &request.request(),
    ) else {
        panic!("the oversized request is rejected");
    };

    assert!(failure.model.is_empty());
    assert!(failure.custom_llm_provider.is_empty());
    assert!(!format!("{failure:?}").contains(&model));
    assert!(!format!("{failure:?}").contains(&provider));
}

fn two_key_object() -> InteractionObject {
    InteractionObject::from([
        (String::from("a"), InteractionJson::Null),
        (String::from("b"), InteractionJson::Null),
    ])
}

fn single_step_input(content: Content) -> InteractionCreateInput {
    InteractionCreateInput::Step(InteractionStep {
        kind: InteractionStepKind::UserInput,
        content: Some(InteractionStepContent::Content(content)),
    })
}

#[test]
fn request_item_limit_counts_function_call_arguments() {
    let call = Content::FunctionCall(FunctionCallContent {
        name: String::from("lookup"),
        arguments: two_key_object(),
        id: String::from("call-1"),
    });
    let request = FixtureRequest::default()
        .model("openai/gpt-4o")
        .input(single_step_input(call));

    assert_item_budget(&request, 3_usize);
}

#[test]
fn request_item_limit_counts_function_result_members() {
    let result = Content::FunctionResult(FunctionResultContent {
        name: None,
        is_error: None,
        result: ToolResultValue::Object(two_key_object()),
        call_id: String::from("call-1"),
    });
    let request = FixtureRequest::default()
        .model("openai/gpt-4o")
        .input(single_step_input(result));

    assert_item_budget(&request, 3_usize);
}

#[test]
fn request_item_limit_counts_content_inside_a_turn() {
    let turn = Turn {
        role: Some(String::from("user")),
        content: Some(TurnContent::Content(vec![text_content(), text_content()])),
    };
    let request = FixtureRequest::default()
        .model("openai/gpt-4o")
        .input(InteractionCreateInput::Turn(turn));

    assert_item_budget(&request, 3_usize);
}

#[test]
fn request_item_limit_counts_members_nested_inside_extra_body() {
    let nested = IndexMap::from([
        (String::from("a"), JsonValue::Null),
        (String::from("b"), JsonValue::Null),
    ]);
    let mut request = FixtureRequest::default().model("openai/gpt-4o");
    request.extra_body = Some(Params::from([(
        String::from("outer"),
        JsonValue::Object(nested),
    )]));

    assert_item_budget(&request, 3_usize);
}
