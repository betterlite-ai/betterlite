use std::time::Duration;

use betterlite_http_fixture::server::serve;
use betterlite_models::controls::json_value::JsonValue;
use secrecy::{ExposeSecret as _, SecretString};

use super::{Call, Fixture, FixtureError, SeenAccess, clients};
use crate::interactions::base::access::ProviderAccess;
use crate::interactions::base::tests::support as base;
use crate::interactions::base::{ClientError, Logging};
use crate::interactions::get::GetInteractionError;
use crate::interactions::get::asynchronous::async_get_interaction;
use crate::interactions::get::synchronous::get_interaction;

fn accessible() -> Fixture {
    Fixture {
        access_answer: Some(ProviderAccess {
            token: SecretString::from("minted-token"),
            project: "fixture-project".to_owned(),
        }),
        ..Fixture::new()
    }
}

fn refusing_access() -> Fixture {
    Fixture {
        fail_access: true,
        ..Fixture::new()
    }
}

fn observed(target: &'static str) -> SeenAccess {
    SeenAccess {
        target,
        token: Some("minted-token".to_owned()),
        project: Some("fixture-project".to_owned()),
    }
}

fn provider_error(result: Result<String, GetInteractionError<FixtureError>>) -> FixtureError {
    match result {
        Err(GetInteractionError::Provider(error)) => error,
        Err(other) => panic!("expected a provider error, got {other:?}"),
        Ok(output) => panic!("expected a provider error, got {output}"),
    }
}

#[test]
fn access_sync_get_hands_the_minted_access_to_the_environment_and_request() {
    let serving = serve(
        base::reply("200 OK", &[("x-request-id", "r1")], "{\"id\":\"int_1\"}"),
        Duration::ZERO,
    )
    .unwrap();
    let fixture = accessible();
    let mut clients = clients();
    let mut logging = Logging::default();

    let output = get_interaction(
        &fixture,
        &mut clients,
        &mut logging,
        None,
        &Call::new(serving.address).request(),
    )
    .unwrap();

    assert_eq!(output, "{\"id\":\"int_1\"}");
    let received = serving.finish().unwrap();
    assert_eq!(
        received.line,
        "GET /projects/fixture-project/interactions/int_1 HTTP/1.1"
    );
    assert!(
        received
            .head
            .contains("authorization: Bearer minted-token\r\n"),
        "{}",
        received.head
    );
    assert_eq!(
        fixture.seen_accesses(),
        vec![observed("environment"), observed("request")]
    );
    let recorded = logging.pre_call.as_ref().unwrap();
    assert_eq!(recorded.api_key.expose_secret(), "");
    assert!(
        !serde_json::to_string(&logging.model_call_details)
            .unwrap()
            .contains("minted-token")
    );
}

#[tokio::test]
async fn access_async_get_hands_the_minted_access_to_the_environment_and_request() {
    let serving = serve(
        base::reply("200 OK", &[("x-request-id", "r1")], "{\"id\":\"int_1\"}"),
        Duration::ZERO,
    )
    .unwrap();
    let fixture = accessible();
    let mut clients = clients();
    let mut logging = Logging::default();

    let output = async_get_interaction(
        &fixture,
        &mut clients,
        &mut logging,
        None,
        &Call::new(serving.address).request(),
    )
    .await
    .unwrap();

    assert_eq!(output, "{\"id\":\"int_1\"}");
    let received = serving.finish().unwrap();
    assert_eq!(
        received.line,
        "GET /projects/fixture-project/interactions/int_1 HTTP/1.1"
    );
    assert!(
        received
            .head
            .contains("authorization: Bearer minted-token\r\n"),
        "{}",
        received.head
    );
    assert_eq!(
        fixture.seen_accesses(),
        vec![observed("environment"), observed("request")]
    );
    let recorded = logging.pre_call.as_ref().unwrap();
    assert_eq!(recorded.api_key.expose_secret(), "");
    assert!(
        !serde_json::to_string(&logging.model_call_details)
            .unwrap()
            .contains("minted-token")
    );
}

#[test]
fn access_sync_get_runs_once_before_validate_environment() {
    let serving = serve(base::reply("200 OK", &[], "{}"), Duration::ZERO).unwrap();
    let fixture = accessible();
    let mut clients = clients();
    let mut logging = Logging::default();

    get_interaction(
        &fixture,
        &mut clients,
        &mut logging,
        None,
        &Call::new(serving.address).request(),
    )
    .unwrap();

    let calls = fixture.calls();
    assert_eq!(calls.first().map(String::as_str), Some("access_blocking|1"));
    assert_eq!(calls.get(1).map(String::as_str), Some("environment||0|1"));
    assert_eq!(
        calls
            .iter()
            .filter(|call| call.starts_with("access"))
            .count(),
        1_usize
    );
    serving.finish().unwrap();
}

#[tokio::test]
async fn access_async_get_runs_once_before_validate_environment() {
    let serving = serve(base::reply("200 OK", &[], "{}"), Duration::ZERO).unwrap();
    let fixture = accessible();
    let mut clients = clients();
    let mut logging = Logging::default();

    async_get_interaction(
        &fixture,
        &mut clients,
        &mut logging,
        None,
        &Call::new(serving.address).request(),
    )
    .await
    .unwrap();

    let calls = fixture.calls();
    assert_eq!(calls.first().map(String::as_str), Some("access|1"));
    assert_eq!(calls.get(1).map(String::as_str), Some("environment||0|1"));
    assert_eq!(
        calls
            .iter()
            .filter(|call| call.starts_with("access"))
            .count(),
        1_usize
    );
    serving.finish().unwrap();
}

#[test]
fn access_sync_get_validates_environment_before_api_base_is_read() {
    let serving = serve(base::reply("200 OK", &[], "{}"), Duration::ZERO).unwrap();
    let fixture = accessible();
    let mut clients = clients();
    let mut logging = Logging::default();
    let mut call = Call::new(serving.address);
    call.params
        .insert("api_base".to_owned(), JsonValue::Bool(true));

    let error =
        get_interaction(&fixture, &mut clients, &mut logging, None, &call.request()).unwrap_err();

    assert!(matches!(
        error,
        GetInteractionError::Parameters(ClientError::FieldType {
            field: "api_base",
            expected: "a string",
        })
    ));
    assert_eq!(
        fixture.calls(),
        vec![
            "access_blocking|1".to_owned(),
            "environment||0|1".to_owned()
        ]
    );
    assert_eq!(fixture.seen_accesses(), vec![observed("environment")]);
    assert!(logging.pre_call.is_none());
    assert!(serving.finish().is_err());
}

#[test]
fn access_sync_get_failure_returns_the_provider_error_without_request_or_pre_call() {
    let serving = serve(base::reply("200 OK", &[], "{}"), Duration::ZERO).unwrap();
    let fixture = refusing_access();
    let mut clients = clients();
    let mut logging = Logging::default();

    let outcome = get_interaction(
        &fixture,
        &mut clients,
        &mut logging,
        None,
        &Call::new(serving.address).request(),
    );

    assert!(matches!(provider_error(outcome), FixtureError::Access));
    assert_eq!(fixture.calls(), vec!["access_blocking|1".to_owned()]);
    assert!(logging.pre_call.is_none());
    assert!(logging.model_call_details.is_empty());
    assert!(serving.finish().is_err());
}

#[tokio::test]
async fn access_async_get_failure_returns_the_provider_error_without_request_or_pre_call() {
    let serving = serve(base::reply("200 OK", &[], "{}"), Duration::ZERO).unwrap();
    let fixture = refusing_access();
    let mut clients = clients();
    let mut logging = Logging::default();

    let outcome = async_get_interaction(
        &fixture,
        &mut clients,
        &mut logging,
        None,
        &Call::new(serving.address).request(),
    )
    .await;

    assert!(matches!(provider_error(outcome), FixtureError::Access));
    assert_eq!(fixture.calls(), vec!["access|1".to_owned()]);
    assert!(logging.pre_call.is_none());
    assert!(logging.model_call_details.is_empty());
    assert!(serving.finish().is_err());
}
