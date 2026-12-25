use std::time::Duration;

use betterlite_http_fixture::server::serve;
use secrecy::{ExposeSecret as _, SecretString};

use super::support::{Call, Fixture, posted, run, run_async};
use crate::interactions::base::Logging;
use crate::interactions::base::tests::support as base;
use crate::interactions::create::CreateOutcome;

fn assert_typed_key_isolated(fixture: &Fixture, logging: &Logging, body: &str) {
    let typed = Some("typed-secret".to_owned());
    assert_eq!(fixture.seen_keys(), vec![typed.clone(), typed]);
    let seen_params = fixture.seen_params();
    assert_eq!(seen_params.len(), 3_usize);
    for params in &seen_params {
        assert_eq!(params.len(), 1_usize);
        assert!(!params.contains_key("api_key"));
        assert!(
            !serde_json::to_string(params)
                .unwrap()
                .contains("typed-secret")
        );
    }
    assert!(!body.contains("typed-secret"));
    assert!(
        !serde_json::to_string(&posted(body))
            .unwrap()
            .contains("typed-secret")
    );
    assert!(
        !serde_json::to_string(&logging.model_call_details)
            .unwrap()
            .contains("typed-secret")
    );
    let recorded = logging.pre_call.as_ref().unwrap();
    assert_eq!(recorded.api_key.expose_secret(), "");
    assert_eq!(
        recorded.headers["x-goog-api-key"].expose_secret(),
        "typed-secret"
    );
}

#[test]
fn typed_key_sync_create_hands_the_key_over_in_the_typed_field() {
    let serving = serve(
        base::reply("200 OK", &[("x-request-id", "r1")], "{\"id\":\"int_1\"}"),
        Duration::ZERO,
    )
    .unwrap();
    let fixture = Fixture {
        data: base::params(r#"{"model": "m", "input": "hello"}"#),
        ..Fixture::new()
    };
    let mut call = Call::new(serving.address);
    call.api_key = Some(SecretString::from("typed-secret"));

    let (outcome, logging) = run(&fixture, &call);

    assert_eq!(
        outcome.unwrap(),
        CreateOutcome::Response("{\"id\":\"int_1\"}".to_owned())
    );
    let received = serving.finish().unwrap();
    assert!(
        received.head.contains("x-goog-api-key: typed-secret\r\n"),
        "{}",
        received.head
    );
    assert_typed_key_isolated(&fixture, &logging, &received.body);
}

#[tokio::test]
async fn typed_key_async_create_hands_the_key_over_in_the_typed_field() {
    let serving = serve(
        base::reply("200 OK", &[("x-request-id", "r1")], "{\"id\":\"int_1\"}"),
        Duration::ZERO,
    )
    .unwrap();
    let fixture = Fixture {
        data: base::params(r#"{"model": "m", "input": "hello"}"#),
        ..Fixture::new()
    };
    let mut call = Call::new(serving.address);
    call.api_key = Some(SecretString::from("typed-secret"));

    let (outcome, logging) = run_async(&fixture, &call).await;

    let CreateOutcome::Response(body) = outcome.unwrap() else {
        panic!("the fixture answers an interaction");
    };
    assert_eq!(body, "{\"id\":\"int_1\"}");
    let received = serving.finish().unwrap();
    assert!(
        received.head.contains("x-goog-api-key: typed-secret\r\n"),
        "{}",
        received.head
    );
    assert_typed_key_isolated(&fixture, &logging, &received.body);
}
