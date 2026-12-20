use std::time::Duration;

use betterlite_http_fixture::server::serve;
use betterlite_models::controls::json_value::JsonValue;
use secrecy::{ExposeSecret as _, SecretString};

use super::support::{Call, Fixture, FixtureError, SeenAccess, async_handler, sync_handler};
use crate::interactions::base::ClientError;
use crate::interactions::base::access::ProviderAccess;
use crate::interactions::base::tests::support as base;
use crate::interactions::lifecycle::LifecycleError;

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

fn provider_error<Output>(result: Result<Output, LifecycleError<FixtureError>>) -> FixtureError {
    match result {
        Err(LifecycleError::Provider(error)) => error,
        Err(other) => panic!("expected a provider error, got {other:?}"),
        Ok(_output) => panic!("expected a provider error, got a success"),
    }
}

#[test]
fn access_sync_delete_hands_the_minted_access_to_the_environment_and_request() {
    let serving = serve(base::reply("200 OK", &[], "{}"), Duration::ZERO).unwrap();
    let fixture = accessible();
    let mut handler = sync_handler(&fixture);

    let output = handler
        .delete_interaction(&Call::new(serving.address).request())
        .unwrap();

    assert_eq!(output, "{}");
    let received = serving.finish().unwrap();
    assert_eq!(
        received.line,
        "DELETE /projects/fixture-project/interactions/int_1 HTTP/1.1"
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
        vec![observed("environment"), observed("delete")]
    );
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
    let recorded = handler.logging.pre_call.as_ref().unwrap();
    assert_eq!(recorded.api_key.expose_secret(), "");
    assert!(
        !serde_json::to_string(&handler.logging.model_call_details)
            .unwrap()
            .contains("minted-token")
    );
}

#[tokio::test]
async fn access_async_delete_hands_the_minted_access_to_the_environment_and_request() {
    let serving = serve(base::reply("200 OK", &[], "{}"), Duration::ZERO).unwrap();
    let fixture = accessible();
    let mut handler = async_handler(&fixture);

    let output = handler
        .async_delete_interaction(&Call::new(serving.address).request())
        .await
        .unwrap();

    assert_eq!(output, "{}");
    let received = serving.finish().unwrap();
    assert_eq!(
        received.line,
        "DELETE /projects/fixture-project/interactions/int_1 HTTP/1.1"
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
        vec![observed("environment"), observed("delete")]
    );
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
    let recorded = handler.logging.pre_call.as_ref().unwrap();
    assert_eq!(recorded.api_key.expose_secret(), "");
    assert!(
        !serde_json::to_string(&handler.logging.model_call_details)
            .unwrap()
            .contains("minted-token")
    );
}

#[test]
fn access_sync_cancel_hands_the_minted_access_to_the_environment_and_request() {
    let serving = serve(base::reply("200 OK", &[], "{}"), Duration::ZERO).unwrap();
    let fixture = accessible();
    let mut handler = sync_handler(&fixture);

    let output = handler
        .cancel_interaction(&Call::new(serving.address).request())
        .unwrap();

    assert_eq!(output, "{}");
    let received = serving.finish().unwrap();
    assert_eq!(
        received.line,
        "POST /projects/fixture-project/interactions/int_1:cancel HTTP/1.1"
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
        vec![observed("environment"), observed("cancel")]
    );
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
    let recorded = handler.logging.pre_call.as_ref().unwrap();
    assert_eq!(recorded.api_key.expose_secret(), "");
    assert!(
        !serde_json::to_string(&handler.logging.model_call_details)
            .unwrap()
            .contains("minted-token")
    );
}

#[tokio::test]
async fn access_async_cancel_hands_the_minted_access_to_the_environment_and_request() {
    let serving = serve(base::reply("200 OK", &[], "{}"), Duration::ZERO).unwrap();
    let fixture = accessible();
    let mut handler = async_handler(&fixture);

    let output = handler
        .async_cancel_interaction(&Call::new(serving.address).request())
        .await
        .unwrap();

    assert_eq!(output, "{}");
    let received = serving.finish().unwrap();
    assert_eq!(
        received.line,
        "POST /projects/fixture-project/interactions/int_1:cancel HTTP/1.1"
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
        vec![observed("environment"), observed("cancel")]
    );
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
    let recorded = handler.logging.pre_call.as_ref().unwrap();
    assert_eq!(recorded.api_key.expose_secret(), "");
    assert!(
        !serde_json::to_string(&handler.logging.model_call_details)
            .unwrap()
            .contains("minted-token")
    );
}

#[test]
fn access_sync_delete_validates_environment_before_api_base_is_read() {
    let serving = serve(base::reply("200 OK", &[], "{}"), Duration::ZERO).unwrap();
    let fixture = accessible();
    let mut handler = sync_handler(&fixture);
    let mut call = Call::new(serving.address);
    call.params
        .insert("api_base".to_owned(), JsonValue::Bool(true));

    let error = handler.delete_interaction(&call.request()).unwrap_err();

    assert!(matches!(
        error,
        LifecycleError::Parameters(ClientError::FieldType {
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
    assert!(handler.logging.pre_call.is_none());
    assert!(serving.finish().is_err());
}

#[test]
fn access_sync_delete_failure_returns_the_provider_error_without_request_or_pre_call() {
    let serving = serve(base::reply("200 OK", &[], "{}"), Duration::ZERO).unwrap();
    let fixture = refusing_access();
    let mut handler = sync_handler(&fixture);

    let outcome = handler.delete_interaction(&Call::new(serving.address).request());

    assert!(matches!(provider_error(outcome), FixtureError::Access));
    assert_eq!(fixture.calls(), vec!["access_blocking|1".to_owned()]);
    assert!(handler.logging.pre_call.is_none());
    assert!(handler.logging.model_call_details.is_empty());
    assert!(serving.finish().is_err());
}

#[tokio::test]
async fn access_async_delete_failure_returns_the_provider_error_without_request_or_pre_call() {
    let serving = serve(base::reply("200 OK", &[], "{}"), Duration::ZERO).unwrap();
    let fixture = refusing_access();
    let mut handler = async_handler(&fixture);

    let outcome = handler
        .async_delete_interaction(&Call::new(serving.address).request())
        .await;

    assert!(matches!(provider_error(outcome), FixtureError::Access));
    assert_eq!(fixture.calls(), vec!["access|1".to_owned()]);
    assert!(handler.logging.pre_call.is_none());
    assert!(handler.logging.model_call_details.is_empty());
    assert!(serving.finish().is_err());
}

#[test]
fn access_sync_cancel_failure_returns_the_provider_error_without_request_or_pre_call() {
    let serving = serve(base::reply("200 OK", &[], "{}"), Duration::ZERO).unwrap();
    let fixture = refusing_access();
    let mut handler = sync_handler(&fixture);

    let outcome = handler.cancel_interaction(&Call::new(serving.address).request());

    assert!(matches!(provider_error(outcome), FixtureError::Access));
    assert_eq!(fixture.calls(), vec!["access_blocking|1".to_owned()]);
    assert!(handler.logging.pre_call.is_none());
    assert!(handler.logging.model_call_details.is_empty());
    assert!(serving.finish().is_err());
}

#[tokio::test]
async fn access_async_cancel_failure_returns_the_provider_error_without_request_or_pre_call() {
    let serving = serve(base::reply("200 OK", &[], "{}"), Duration::ZERO).unwrap();
    let fixture = refusing_access();
    let mut handler = async_handler(&fixture);

    let outcome = handler
        .async_cancel_interaction(&Call::new(serving.address).request())
        .await;

    assert!(matches!(provider_error(outcome), FixtureError::Access));
    assert_eq!(fixture.calls(), vec!["access|1".to_owned()]);
    assert!(handler.logging.pre_call.is_none());
    assert!(handler.logging.model_call_details.is_empty());
    assert!(serving.finish().is_err());
}
