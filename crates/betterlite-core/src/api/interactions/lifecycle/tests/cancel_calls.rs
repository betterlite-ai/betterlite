use std::time::Duration;

use betterlite_error::error::ErrorClass;
use betterlite_http::interactions::base::{ClientError, Logging};
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_test_ports::refused_port::RefusedPort;
use serde_json::Number;

use crate::api::interactions::lifecycle::error::{InteractionLifecycleError, failure};
use crate::api::interactions::lifecycle::{acancel, cancel};

use super::support::{
    Call, FixtureError, Script, answer, assert_typed_key_handed_over, base, deps, fixture, host,
    redactor, registry_with, state, text,
};

#[test]
fn cancel_posts_the_transformed_body_and_withdraws_its_own_async_flag() {
    let serving = serve(reply("200 fixture", &[], "{}"), Duration::ZERO).unwrap();
    let config = fixture();
    let call = Call::new("int-3")
        .at(serving.address)
        .kwarg("adelete_interaction", Json::Bool(true))
        .kwarg("acancel_interaction", Json::Bool(true));
    let mut http = Logging::default();
    let mut logging = state("gemini-2.5-flash", "call-1");
    let redactor = redactor();
    let result = cancel(
        &config,
        deps(&mut http, &mut logging, &redactor),
        &call.request(),
    )
    .expect("the fixture answers");
    assert_eq!(result.id.as_deref(), Some("int-1"));
    assert_eq!(result.status.as_deref(), Some("cancelled"));
    assert_eq!(
        logging.optional_params.get("interaction_id"),
        Some(&text("int-3"))
    );
    assert_eq!(logging.custom_llm_provider.as_deref(), Some("gemini"));
    let params = config.params();
    assert_eq!(params.get("acancel_interaction"), None);
    assert_eq!(
        params.get("adelete_interaction"),
        Some(&JsonValue::Bool(true))
    );
    let received = serving.finish().unwrap();
    assert_eq!(
        received.line,
        "POST /v1beta/interactions/int-3:cancel HTTP/1.1"
    );
    assert_eq!(received.body, r#"{"state":"cancelled"}"#);
}

#[tokio::test]
async fn acancel_keeps_the_callers_logging_details_and_records_its_pre_call() {
    let serving = serve(reply("200 fixture", &[], "{}"), Duration::ZERO).unwrap();
    let config = fixture();
    let call = Call::new("interaction-1").at(serving.address);
    let details = JsonValue::Text("seeded".to_owned());
    let mut http = Logging::default();
    http.model_call_details
        .insert("seeded".to_owned(), details.clone());
    let mut logging = state("gemini-2.5-flash", "call-1");
    let redactor = redactor();
    acancel(
        &config,
        deps(&mut http, &mut logging, &redactor),
        &call.request(),
    )
    .await
    .expect("the cancellation answers");
    let pre_call = http
        .pre_call
        .as_ref()
        .expect("the handler records its pre-call");
    assert_eq!(pre_call.input, "interaction-1");
    assert_eq!(
        pre_call.api_base,
        format!(
            "{}/v1beta/interactions/interaction-1:cancel",
            base(serving.address)
        )
    );
    assert_eq!(http.model_call_details.get("seeded"), Some(&details));
    drop(serving.finish().unwrap());
}

#[test]
fn cancel_rejects_a_provider_without_an_interactions_api_as_a_bad_request() {
    let config = fixture();
    let call = Call::new("int-1").provider("openai");
    let mut http = Logging::default();
    let mut logging = state("gemini-2.5-flash", "call-1");
    let redactor = redactor();
    let failed = cancel(
        &config,
        deps(&mut http, &mut logging, &redactor),
        &call.request(),
    )
    .expect_err("openai has no interactions API");
    assert_eq!(
        failed.error.to_string(),
        "Interactions API not supported for: openai"
    );
    let ErrorClass::BadRequest(details) = &failed.class else {
        panic!("expected a bad request, got {:?}", failed.class);
    };
    assert_eq!(details.status.0, 400);
    assert_eq!(details.model.as_deref(), Some(""));
    assert_eq!(details.provider.as_deref(), Some("openai"));
    assert_eq!(
        details.message,
        "Interactions API not supported for: openai"
    );
}

#[test]
fn cancel_maps_a_client_unknown_provider_to_a_bad_request() {
    let fault: InteractionLifecycleError<FixtureError> =
        InteractionLifecycleError::Client(Box::new(ClientError::UnknownProvider {
            provider: "nope".to_owned(),
        }));
    let failed = failure(fault, "nope", &redactor());
    let ErrorClass::BadRequest(details) = &failed.class else {
        panic!("expected a bad request, got {:?}", failed.class);
    };
    assert_eq!(details.status.0, 400);
    assert_eq!(details.model.as_deref(), Some(""));
    assert_eq!(details.provider.as_deref(), Some("nope"));
    assert_eq!(
        details.message,
        "\"nope\" is not a provider betterlite knows"
    );
}

#[tokio::test]
async fn acancel_posts_the_transformed_body_without_settling() {
    let serving = serve(reply("200 fixture", &[], "{}"), Duration::ZERO).unwrap();
    let config = fixture();
    let call = Call::new("interaction-1").at(serving.address);
    let settlement_host = host();
    let _registry = registry_with(settlement_host.clone());
    let script = Script::returning(answer());
    let mut http = Logging::default();
    let mut logging = state("gemini-2.5-flash", "call-1");
    let redactor = redactor();
    let result = acancel(
        &config,
        deps(&mut http, &mut logging, &redactor),
        &call.request(),
    )
    .await
    .expect("the cancellation answers");
    assert_eq!(result.id.as_deref(), Some("int-1"));
    assert_eq!(script.calls(), 0);
    assert!(settlement_host.billed().is_empty());
    let received = serving.finish().unwrap();
    assert_eq!(
        received.line,
        "POST /v1beta/interactions/interaction-1:cancel HTTP/1.1"
    );
    assert_eq!(received.body, r#"{"state":"cancelled"}"#);
}

#[test]
fn typed_key_cancel_hands_the_kwargs_key_over_in_the_typed_field() {
    let serving = serve(reply("200 fixture", &[], "{}"), Duration::ZERO).unwrap();
    let config = fixture();
    let call = Call::new("int-3")
        .at(serving.address)
        .kwarg("api_key", text("kwarg-secret"));
    let mut http = Logging::default();
    let mut logging = state("gemini-2.5-flash", "call-1");
    let redactor = redactor();

    let result = cancel(
        &config,
        deps(&mut http, &mut logging, &redactor),
        &call.request(),
    )
    .expect("the fixture answers");

    assert_eq!(result.id.as_deref(), Some("int-1"));
    assert_typed_key_handed_over(&config, &http);
    let received = serving.finish().unwrap();
    assert_eq!(
        received.line,
        "POST /v1beta/interactions/int-3:cancel HTTP/1.1"
    );
    assert_eq!(received.body, r#"{"state":"cancelled"}"#);
    assert!(!received.head.to_ascii_lowercase().contains("kwarg-secret"));
    assert!(!received.body.contains("kwarg-secret"));
}

#[test]
fn typed_key_cancel_refuses_a_non_string_kwargs_api_key() {
    let refused = RefusedPort::bind().expect("a refused port");
    let config = fixture();
    let call = Call::new("int-3")
        .at(refused.address)
        .kwarg("api_key", Json::Number(Number::from(7_i32)));
    let mut http = Logging::default();
    let mut logging = state("gemini-2.5-flash", "call-1");
    let redactor = redactor();

    let failed = cancel(
        &config,
        deps(&mut http, &mut logging, &redactor),
        &call.request(),
    )
    .expect_err("a number is no API key");

    let ErrorClass::BadRequest(details) = &failed.class else {
        panic!("expected a bad request, got {:?}", failed.class);
    };
    assert_eq!(details.status.0, 400);
    assert_eq!(details.model.as_deref(), Some(""));
    assert_eq!(details.provider.as_deref(), Some("gemini"));
    assert_eq!(details.message, "litellm_params.api_key must be a string");
    assert_eq!(details.body_param.as_deref(), Some("api_key"));
    assert!(config.environments().is_empty());
    assert!(config.requests().is_empty());
    assert!(http.pre_call.is_none());
    assert!(logging.optional_params.is_empty());
}
