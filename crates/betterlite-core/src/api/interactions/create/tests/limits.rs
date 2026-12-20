use std::sync::Arc;

use betterlite_error::error::ErrorClass;
use betterlite_interactions::poll_settings::PollSettings;

use crate::api::interactions::create::tests::fakes::Operation;
use crate::api::interactions::create::tests::support::{
    AsyncHarness, Config, FixtureRequest, Lookup, ResolutionFixture, SyncHarness, fetch_error,
    long_poll_settings, text,
};
use crate::api::interactions::create::{acreate, create};

fn assert_limit_class(class: &ErrorClass, status: u16, kind: &str, param: &str, code: &str) {
    let ErrorClass::Api(details) = class else {
        panic!("a collection limit is an API error");
    };
    assert_eq!(details.status, status);
    assert_eq!(details.context.body_type.as_deref(), Some(kind));
    assert_eq!(details.context.body_param.as_deref(), Some(param));
    assert_eq!(details.context.body_code.as_deref(), Some(code));
}

#[test]
fn request_json_limit_accepts_exact_size_and_rejects_one_more_byte() {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let mut harness = SyncHarness::new();
    let lookup = Lookup::new(None);
    let operation = Operation::new();
    let request = FixtureRequest::default().model("openai/gpt-4o");
    harness.limits.max_json_bytes = 19_usize;

    create(
        harness.deps(&context),
        &lookup,
        &operation,
        String::from("exact bytes"),
        &request.request(),
    )
    .expect("the exact payload size is accepted");
    assert_eq!(operation.calls().len(), 1_usize);

    harness.limits.max_json_bytes = 18_usize;
    let Err(failure) = create(
        harness.deps(&context),
        &lookup,
        &operation,
        String::from("too many bytes"),
        &request.request(),
    ) else {
        panic!("one byte over the limit is rejected");
    };

    assert_limit_class(
        &failure.class,
        413,
        "invalid_request_error",
        "body",
        "request_too_large",
    );
    assert_eq!(operation.calls().len(), 1_usize);
    assert!(lookup.seen().is_empty());
}

fn header_request() -> FixtureRequest {
    let mut request = FixtureRequest::default().model("openai/gpt-4o");
    request
        .extra_headers
        .insert(String::from("x-test"), String::from("abcdef"));
    request
}

fn single_item_request() -> FixtureRequest {
    FixtureRequest::default()
        .model("openai/gpt-4o")
        .kwarg("tag", text("x"))
}

#[test]
fn request_header_limit_accepts_exact_size_and_rejects_one_more_byte() {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let mut harness = SyncHarness::new();
    let lookup = Lookup::new(None);
    let operation = Operation::new();
    let request = header_request();
    harness.limits.max_event_bytes = 12_usize;

    create(
        harness.deps(&context),
        &lookup,
        &operation,
        String::from("exact headers"),
        &request.request(),
    )
    .expect("the exact header size is accepted");
    assert_eq!(operation.calls().len(), 1_usize);

    harness.limits.max_event_bytes = 11_usize;
    let Err(failure) = create(
        harness.deps(&context),
        &lookup,
        &operation,
        String::from("too many header bytes"),
        &request.request(),
    ) else {
        panic!("one header byte over the limit is rejected");
    };

    assert_limit_class(
        &failure.class,
        502,
        "bad_gateway",
        "stream",
        "event_too_large",
    );
    assert_eq!(operation.calls().len(), 1_usize);
}

#[test]
fn request_collection_limit_accepts_exact_count_and_rejects_overflow() {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let mut harness = SyncHarness::new();
    let lookup = Lookup::new(None);
    let operation = Operation::new();
    let request = single_item_request();
    harness.limits.max_items = 1_usize;

    create(
        harness.deps(&context),
        &lookup,
        &operation,
        String::from("exact items"),
        &request.request(),
    )
    .expect("the exact item count is accepted");
    assert_eq!(operation.calls().len(), 1_usize);

    harness.limits.max_items = 0_usize;
    let Err(failure) = create(
        harness.deps(&context),
        &lookup,
        &operation,
        String::from("too many items"),
        &request.request(),
    ) else {
        panic!("one item over the limit is rejected");
    };

    assert_limit_class(
        &failure.class,
        400,
        "invalid_request_error",
        "input",
        "too_many_items",
    );
    assert_eq!(operation.calls().len(), 1_usize);
}

#[test]
fn native_request_limit_rejects_before_lookup_or_transform() {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let mut harness = SyncHarness::new();
    harness.limits.max_json_bytes = 0_usize;
    let config = Arc::new(Config::default());
    let lookup = Lookup::new(Some(Arc::clone(&config)));
    let operation = Operation::new();
    let request = FixtureRequest::default()
        .model("gemini-2.5-flash")
        .provider("gemini");

    let Err(failure) = create(
        harness.deps(&context),
        &lookup,
        &operation,
        String::from("native limit context"),
        &request.request(),
    ) else {
        panic!("the oversized native request is rejected");
    };

    assert_limit_class(
        &failure.class,
        413,
        "invalid_request_error",
        "body",
        "request_too_large",
    );
    assert!(lookup.seen().is_empty());
    assert!(config.environments().is_empty());
    assert!(config.transforms().is_empty());
    assert!(config.calls().is_empty());
    assert!(operation.calls().is_empty());
}

#[tokio::test]
async fn async_bridge_limit_rejects_before_dispatch() {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let mut harness = AsyncHarness::new();
    harness.limits.max_items = 0_usize;
    let lookup = Lookup::new(None);
    let operation = Operation::new();
    let request = FixtureRequest::default()
        .model("openai/gpt-4o")
        .kwarg("tag", text("x"));
    let settings = PollSettings {
        enabled: false,
        ..long_poll_settings()
    };

    let Err(failure) = acreate(
        harness.deps(&context, fetch_error(), settings),
        &lookup,
        &operation,
        String::from("async limit context"),
        &request.request(),
    )
    .await
    else {
        panic!("the oversized async request is rejected");
    };

    assert_limit_class(
        &failure.class,
        400,
        "invalid_request_error",
        "input",
        "too_many_items",
    );
    assert!(operation.calls().is_empty());
}
