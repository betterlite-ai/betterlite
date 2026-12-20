use std::sync::Arc;

use betterlite_http::interactions::base::Params;
use betterlite_interactions::poll_settings::PollSettings;

use super::{native_fixture, native_request};
use crate::api::interactions::create::tests::fakes::Operation;
use crate::api::interactions::create::tests::support::{
    AsyncHarness, Config, INTERACTION_BODY, Lookup, ResolutionFixture, SyncHarness, fetch_error,
    long_poll_settings,
};
use crate::api::interactions::create::{CreateAnswer, acreate, create};

fn assert_key_free(params: &Params) {
    assert_eq!(params.len(), 1_usize);
    assert!(params.contains_key("api_base"));
    assert!(!params.contains_key("api_key"));
    assert!(
        !serde_json::to_string(params)
            .unwrap()
            .contains("configured-secret")
    );
}

fn assert_native_key_isolated(config: &Config, body: &str) {
    let environments = config.environments();
    let [environment] = environments.as_slice() else {
        panic!("expected one environment observation, got {environments:?}");
    };
    let urls = config.urls();
    let [url] = urls.as_slice() else {
        panic!("expected one url observation, got {urls:?}");
    };
    let transforms = config.transforms();
    let [transform] = transforms.as_slice() else {
        panic!("expected one transform observation, got {transforms:?}");
    };
    assert_eq!(environment.api_key.as_deref(), Some("configured-secret"));
    assert_eq!(url.api_key.as_deref(), Some("configured-secret"));
    let environment_params = environment
        .litellm_params
        .as_ref()
        .expect("the environment receives litellm_params");
    assert_key_free(environment_params);
    assert_key_free(&url.litellm_params);
    assert_key_free(&transform.litellm_params);
    assert!(
        !serde_json::to_string(&transform.optional_params)
            .unwrap()
            .contains("configured-secret")
    );
    assert!(!body.contains("configured-secret"));
}

#[test]
fn typed_key_sync_native_create_hands_the_endpoint_key_over_in_the_typed_field() {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let mut harness = SyncHarness::new();
    let config = Arc::new(Config::default());
    let lookup = Lookup::new(Some(Arc::clone(&config)));
    let serving = native_fixture(INTERACTION_BODY);
    let api_base = format!("http://{}", serving.address);
    harness.set_endpoint(&api_base, "configured-secret");
    let request = native_request();

    let answer = create(
        harness.deps(&context),
        &lookup,
        &Operation::new(),
        String::from("typed key sync context"),
        &request.request(),
    )
    .expect("the native provider returns a response");

    assert!(matches!(answer, CreateAnswer::Complete(_)));
    let recorded = serving.finish().expect("the native response server exits");
    assert_eq!(recorded.line, "POST /v1beta/interactions HTTP/1.1");
    assert_native_key_isolated(&config, &recorded.body);
}

#[tokio::test]
async fn typed_key_async_native_create_hands_the_endpoint_key_over_in_the_typed_field() {
    let resolution = ResolutionFixture::new();
    let context = resolution.context();
    let mut harness = AsyncHarness::new();
    let config = Arc::new(Config::default());
    let lookup = Lookup::new(Some(Arc::clone(&config)));
    let serving = native_fixture(INTERACTION_BODY);
    let api_base = format!("http://{}", serving.address);
    harness.set_endpoint(&api_base, "configured-secret");
    let request = native_request();
    let settings = PollSettings {
        enabled: false,
        ..long_poll_settings()
    };

    let answer = acreate(
        harness.deps(&context, fetch_error(), settings),
        &lookup,
        &Operation::new(),
        String::from("typed key async context"),
        &request.request(),
    )
    .await
    .expect("the native provider returns an async response");

    assert!(matches!(answer, CreateAnswer::Complete(_)));
    let recorded = serving.finish().expect("the native response server exits");
    assert_eq!(recorded.line, "POST /v1beta/interactions HTTP/1.1");
    assert_native_key_isolated(&config, &recorded.body);
}
