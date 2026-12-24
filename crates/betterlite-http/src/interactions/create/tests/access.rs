use std::time::Duration;

use betterlite_http_fixture::server::serve;
use secrecy::{ExposeSecret as _, SecretString};

use super::support::{Call, Fixture, FixtureError, SeenAccess, provider_error, run, run_async};
use crate::interactions::base::access::ProviderAccess;
use crate::interactions::base::tests::support as base;
use crate::interactions::create::CreateOutcome;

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

#[test]
fn access_sync_create_hands_the_minted_access_to_the_environment_and_url() {
    let serving = serve(base::reply("200 OK", &[], "{}"), Duration::ZERO).unwrap();
    let fixture = accessible();
    let call = Call::new(serving.address);

    let (outcome, logging) = run(&fixture, &call);

    assert_eq!(outcome.unwrap(), CreateOutcome::Response("{}".to_owned()));
    let received = serving.finish().unwrap();
    assert_eq!(
        received.head.lines().next(),
        Some("POST /projects/fixture-project/interactions HTTP/1.1")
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
        vec![observed("environment"), observed("url")]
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
async fn access_async_create_hands_the_minted_access_to_the_environment_and_url() {
    let serving = serve(base::reply("200 OK", &[], "{}"), Duration::ZERO).unwrap();
    let fixture = accessible();
    let call = Call::new(serving.address);

    let (outcome, logging) = run_async(&fixture, &call).await;

    let CreateOutcome::Response(body) = outcome.unwrap() else {
        panic!("a non-streaming request returns the response");
    };
    assert_eq!(body, "{}");
    let received = serving.finish().unwrap();
    assert_eq!(
        received.head.lines().next(),
        Some("POST /projects/fixture-project/interactions HTTP/1.1")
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
        vec![observed("environment"), observed("url")]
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
fn access_sync_create_runs_once_before_validate_environment() {
    let serving = serve(base::reply("200 OK", &[], "{}"), Duration::ZERO).unwrap();
    let fixture = accessible();

    let (outcome, _logging) = run(&fixture, &Call::new(serving.address));

    assert_eq!(outcome.unwrap(), CreateOutcome::Response("{}".to_owned()));
    let calls = fixture.calls();
    assert_eq!(calls.first().map(String::as_str), Some("access_blocking|1"));
    assert_eq!(
        calls.get(1).map(String::as_str),
        Some("environment|gemini-2.5-flash|0|1")
    );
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
async fn access_async_create_runs_once_before_validate_environment() {
    let serving = serve(base::reply("200 OK", &[], "{}"), Duration::ZERO).unwrap();
    let fixture = accessible();

    let (outcome, _logging) = run_async(&fixture, &Call::new(serving.address)).await;

    let CreateOutcome::Response(body) = outcome.unwrap() else {
        panic!("a non-streaming request returns the response");
    };
    assert_eq!(body, "{}");
    let calls = fixture.calls();
    assert_eq!(calls.first().map(String::as_str), Some("access|1"));
    assert_eq!(
        calls.get(1).map(String::as_str),
        Some("environment|gemini-2.5-flash|0|1")
    );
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
fn access_sync_create_failure_returns_the_provider_error_without_request_or_pre_call() {
    let serving = serve(base::reply("200 OK", &[], "{}"), Duration::ZERO).unwrap();
    let fixture = refusing_access();

    let (outcome, logging) = run(&fixture, &Call::new(serving.address));

    assert_eq!(provider_error(outcome), FixtureError::Access);
    assert_eq!(fixture.calls(), vec!["access_blocking|1".to_owned()]);
    assert!(logging.pre_call.is_none());
    assert!(logging.model_call_details.is_empty());
    assert!(serving.finish().is_err());
}

#[tokio::test]
async fn access_async_create_failure_returns_the_provider_error_without_request_or_pre_call() {
    let serving = serve(base::reply("200 OK", &[], "{}"), Duration::ZERO).unwrap();
    let fixture = refusing_access();

    let (outcome, logging) = run_async(&fixture, &Call::new(serving.address)).await;

    assert_eq!(provider_error(outcome), FixtureError::Access);
    assert_eq!(fixture.calls(), vec!["access|1".to_owned()]);
    assert!(logging.pre_call.is_none());
    assert!(logging.model_call_details.is_empty());
    assert!(serving.finish().is_err());
}
