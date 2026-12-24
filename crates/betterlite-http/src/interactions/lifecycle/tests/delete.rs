use std::time::Duration;

use betterlite_config::tls::Verification;
use betterlite_http_fixture::server::serve;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_test_ports::refused_port::RefusedPort;
use reqwest::blocking::ClientBuilder as BlockingClientBuilder;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};

use super::support::{
    Call, Fixture, FixtureError, api_key_header, assert_typed_key_isolated, async_handler,
    build_handler, caller_headers, sync_handler,
};
use crate::interactions::base::clients::HttpClients;
use crate::interactions::base::tests::support as base;
use crate::interactions::base::{ClientError, Logging, RequestFailure};
use crate::interactions::lifecycle::{InteractionsHttpHandler, LifecycleError};
use crate::proxy::base_builder;

#[test]
fn delete_interaction_deletes_the_interaction_through_the_config() {
    let serving = serve(
        base::reply("200 OK", &[("x-request-id", "r1")], "{\"id\":\"int_1\"}"),
        Duration::ZERO,
    )
    .unwrap();
    let fixture = Fixture {
        headers: api_key_header(),
        ..Fixture::new()
    };
    let mut call = Call::new(serving.address);
    call.params.insert(
        "custom_llm_provider".to_owned(),
        JsonValue::Text("gemini".to_owned()),
    );
    call.extra_headers = caller_headers(&[("x-caller", "c1")]);
    let mut handler = sync_handler(&fixture);

    let output = handler.delete_interaction(&call.request()).unwrap();

    assert_eq!(output, "{\"id\":\"int_1\"}");
    let address = serving.address;
    let request = serving.finish().unwrap();
    let head = &request.head;
    assert_eq!(request.line, "DELETE /v1beta/interactions/int_1 HTTP/1.1");
    assert!(head.contains("x-goog-api-key: key-1\r\n"), "{head}");
    assert_eq!(
        fixture.calls(),
        vec![
            "access_blocking|2".to_owned(),
            "environment||1|2".to_owned(),
            "delete_request|int_1|1|2".to_owned(),
            "delete_response|200|int_1|int_1|r1".to_owned(),
        ]
    );
    let recorded = handler.logging.pre_call.as_ref().unwrap();
    assert_eq!(recorded.input, "int_1");
    assert_eq!(recorded.api_key.expose_secret(), "");
    assert_eq!(
        recorded.api_base,
        format!("http://{address}/v1beta/interactions/int_1")
    );
    assert_eq!(recorded.headers["x-goog-api-key"].expose_secret(), "key-1");
}

#[test]
fn delete_interaction_sends_no_body_when_the_transform_returns_data() {
    let serving = serve(base::reply("200 OK", &[], "{}"), Duration::ZERO).unwrap();
    let fixture = Fixture {
        delete_data: base::params(r#"{"ignored": "yes"}"#),
        ..Fixture::new()
    };
    let mut handler = sync_handler(&fixture);

    handler
        .delete_interaction(&Call::new(serving.address).request())
        .unwrap();

    let received = serving.finish().unwrap();
    assert!(
        received
            .head
            .starts_with("DELETE /v1beta/interactions/int_1 HTTP/1.1"),
        "{}",
        received.head
    );
    assert!(received.body.is_empty(), "{}", received.body);
}

#[test]
fn delete_interaction_accepts_a_no_content_answer() {
    let serving = serve(base::reply("204 No Content", &[], ""), Duration::ZERO).unwrap();
    let fixture = Fixture::new();
    let mut handler = sync_handler(&fixture);

    let output = handler
        .delete_interaction(&Call::new(serving.address).request())
        .unwrap();

    assert_eq!(output, "");
    assert!(
        fixture
            .calls()
            .contains(&"delete_response|204|int_1|int_1|-".to_owned())
    );
    serving.finish().unwrap();
}

#[test]
fn delete_interaction_turns_a_failing_status_into_the_error_class() {
    let serving = serve(
        base::reply(
            "429 Too Many Requests",
            &[("retry-after", "2")],
            "slow down",
        ),
        Duration::ZERO,
    )
    .unwrap();
    let fixture = Fixture::new();
    let mut handler = sync_handler(&fixture);

    let error = handler
        .delete_interaction(&Call::new(serving.address).request())
        .unwrap_err();

    assert!(matches!(
        error,
        LifecycleError::Provider(FixtureError::Refused(429))
    ));
    let recorded_calls = fixture.calls();
    assert_eq!(
        recorded_calls.last().map(String::as_str),
        Some("error|429|slow down|2")
    );
    assert!(
        recorded_calls
            .iter()
            .all(|recorded| !recorded.starts_with("delete_response|"))
    );
    serving.finish().unwrap();
}

#[test]
fn delete_interaction_reads_a_non_utf8_error_body_as_replacement_text() {
    let body = b"bad \xff bytes";
    let mut answer = format!(
        "HTTP/1.1 500 Internal Server Error\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    answer.extend_from_slice(body);
    let serving = serve(answer, Duration::ZERO).unwrap();
    let fixture = Fixture::new();
    let mut handler = sync_handler(&fixture);

    let error = handler
        .delete_interaction(&Call::new(serving.address).request())
        .unwrap_err();

    assert!(matches!(
        error,
        LifecycleError::Provider(FixtureError::Refused(500))
    ));
    assert_eq!(
        fixture.calls().last().map(String::as_str),
        Some("error|500|bad \u{fffd} bytes|-")
    );
    serving.finish().unwrap();
}

#[test]
fn delete_interaction_keeps_a_transform_error_out_of_the_error_handler() {
    let serving = serve(base::reply("200 OK", &[], "{}"), Duration::ZERO).unwrap();
    let fixture = Fixture {
        fail_transform_status: Some(200),
        ..Fixture::new()
    };
    let mut handler = sync_handler(&fixture);

    let error = handler
        .delete_interaction(&Call::new(serving.address).request())
        .unwrap_err();

    assert!(matches!(
        error,
        LifecycleError::Provider(FixtureError::Refused(200))
    ));
    assert!(
        fixture
            .calls()
            .iter()
            .all(|call| !call.starts_with("error|"))
    );
    serving.finish().unwrap();
}

#[test]
fn delete_interaction_passes_a_transport_failure_through_the_error_handler() {
    let fixture = Fixture::new();
    let mut handler = sync_handler(&fixture);
    let refused = RefusedPort::bind().unwrap();

    let error = handler
        .delete_interaction(&Call::new(refused.address).request())
        .unwrap_err();

    assert!(matches!(
        error,
        LifecycleError::Transport(RequestFailure::Transport(_))
    ));
    assert!(
        fixture
            .calls()
            .iter()
            .all(|call| !call.starts_with("error|"))
    );
}

#[test]
fn delete_interaction_passes_an_invalid_url_through_the_error_handler() {
    let fixture = Fixture::new();
    let mut handler = sync_handler(&fixture);
    let refused = RefusedPort::bind().unwrap();
    let mut call = Call::new(refused.address);
    call.params.insert(
        "api_base".to_owned(),
        JsonValue::Text("not a url".to_owned()),
    );

    let error = handler.delete_interaction(&call.request()).unwrap_err();

    assert!(matches!(
        error,
        LifecycleError::Transport(RequestFailure::Url(_))
    ));
}

#[test]
fn delete_interaction_does_not_follow_a_redirect() {
    let serving = serve(
        base::reply(
            "302 Found",
            &[("location", "http://127.0.0.1:1/elsewhere")],
            "",
        ),
        Duration::ZERO,
    )
    .unwrap();
    let fixture = Fixture::new();
    let mut handler = sync_handler(&fixture);

    let error = handler
        .delete_interaction(&Call::new(serving.address).request())
        .unwrap_err();

    assert!(matches!(
        error,
        LifecycleError::Provider(FixtureError::Refused(302))
    ));
    assert!(
        fixture
            .calls()
            .iter()
            .all(|call| !call.starts_with("delete_response|"))
    );
    serving.finish().unwrap();
}

#[test]
fn delete_interaction_sends_the_given_timeout() {
    let serving = serve(base::reply("200 OK", &[], "{}"), Duration::from_millis(500)).unwrap();
    let fixture = Fixture::new();
    let mut handler = sync_handler(&fixture);
    let mut call = Call::new(serving.address);
    call.timeout = Some(Duration::from_millis(50));
    call.request_timeout = Duration::from_secs(10);

    let error = handler.delete_interaction(&call.request()).unwrap_err();

    assert!(matches!(
        error,
        LifecycleError::Transport(RequestFailure::Transport(source)) if source.is_timeout()
    ));
    serving.finish().unwrap();
}

#[test]
fn delete_interaction_falls_back_to_the_request_timeout() {
    let serving = serve(base::reply("200 OK", &[], "{}"), Duration::from_millis(500)).unwrap();
    let fixture = Fixture::new();
    let mut handler = sync_handler(&fixture);
    let mut call = Call::new(serving.address);
    call.request_timeout = Duration::from_millis(50);

    let error = handler.delete_interaction(&call.request()).unwrap_err();

    assert!(matches!(
        error,
        LifecycleError::Transport(RequestFailure::Transport(source)) if source.is_timeout()
    ));
    serving.finish().unwrap();
}

#[test]
fn delete_interaction_prefers_the_given_timeout_over_the_request_timeout() {
    let serving = serve(base::reply("200 OK", &[], "{}"), Duration::from_millis(200)).unwrap();
    let fixture = Fixture::new();
    let mut handler = sync_handler(&fixture);
    let mut call = Call::new(serving.address);
    call.timeout = Some(Duration::from_secs(2));
    call.request_timeout = Duration::from_millis(50);

    let output = handler.delete_interaction(&call.request()).unwrap();

    assert_eq!(output, "{}");
    serving.finish().unwrap();
}

#[test]
fn delete_interaction_uses_a_supplied_client() {
    let serving = serve(base::reply("200 OK", &[], "{}"), Duration::ZERO).unwrap();
    let fixture = Fixture::new();
    let supplied = BlockingClientBuilder::new()
        .timeout(Duration::from_millis(20))
        .build()
        .unwrap();
    let mut handler = build_handler(&fixture, Some(supplied));

    let output = handler
        .delete_interaction(&Call::new(serving.address).request())
        .unwrap();

    assert_eq!(output, "{}");
    assert!(handler.clients.sync_clients.is_empty());
    serving.finish().unwrap();
}

#[test]
fn delete_interaction_builds_the_client_before_validating_headers() {
    let fixture = Fixture::new();
    let mut handler = sync_handler(&fixture);
    let refused = RefusedPort::bind().unwrap();
    let mut call = Call::new(refused.address);
    call.params
        .insert("ssl_verify".to_owned(), JsonValue::Text("yes".to_owned()));

    let error = handler.delete_interaction(&call.request()).unwrap_err();

    assert!(matches!(
        error,
        LifecycleError::Client(ClientError::FieldType {
            field: "ssl_verify",
            ..
        })
    ));
    assert!(fixture.calls().is_empty());
}

#[test]
fn typed_key_delete_hands_the_key_over_in_the_typed_field() {
    let serving = serve(
        base::reply("200 OK", &[("x-request-id", "r1")], "{\"id\":\"int_1\"}"),
        Duration::ZERO,
    )
    .unwrap();
    let fixture = Fixture::new();
    let mut call = Call::new(serving.address);
    call.api_key = Some(SecretString::from("typed-secret"));
    let mut handler = sync_handler(&fixture);

    let output = handler.delete_interaction(&call.request()).unwrap();

    assert_eq!(output, "{\"id\":\"int_1\"}");
    let received = serving.finish().unwrap();
    assert_eq!(received.line, "DELETE /v1beta/interactions/int_1 HTTP/1.1");
    assert!(
        received.head.contains("x-goog-api-key: typed-secret\r\n"),
        "{}",
        received.head
    );
    assert!(received.body.is_empty(), "{}", received.body);
    assert_typed_key_isolated(&fixture, &handler.logging);
}

#[tokio::test]
async fn typed_key_async_delete_hands_the_key_over_in_the_typed_field() {
    let serving = serve(
        base::reply("200 OK", &[("x-request-id", "r1")], "{\"id\":\"int_1\"}"),
        Duration::ZERO,
    )
    .unwrap();
    let fixture = Fixture::new();
    let mut call = Call::new(serving.address);
    call.api_key = Some(SecretString::from("typed-secret"));
    let mut handler = async_handler(&fixture);

    let output = handler
        .async_delete_interaction(&call.request())
        .await
        .unwrap();

    assert_eq!(output, "{\"id\":\"int_1\"}");
    let received = serving.finish().unwrap();
    assert_eq!(received.line, "DELETE /v1beta/interactions/int_1 HTTP/1.1");
    assert!(
        received.head.contains("x-goog-api-key: typed-secret\r\n"),
        "{}",
        received.head
    );
    assert!(received.body.is_empty(), "{}", received.body);
    assert_typed_key_isolated(&fixture, &handler.logging);
}

#[rstest]
#[case::unsupported_scheme("https://127.0.0.1:1", "UnsupportedProxyScheme { scheme: \"https\" }")]
#[case::invalid_url("http://", "InvalidProxyUrl { name: \"http\" }")]
fn delete_interaction_refuses_a_proxy_it_cannot_use_instead_of_connecting_directly(
    #[case] proxy: &str,
    #[case] expected: &str,
) {
    let fixture = Fixture::new();
    let mut handler = InteractionsHttpHandler {
        config: &fixture,
        clients: HttpClients::new(
            base::policy(Verification::Enabled, None),
            base::proxy_policy(&[("HTTP_PROXY", proxy)]),
        ),
        logging: Logging::default(),
        supplied: None,
    };
    let refused = RefusedPort::bind().unwrap();

    let error = handler
        .delete_interaction(&Call::new(refused.address).request())
        .unwrap_err();

    assert!(
        matches!(&error, LifecycleError::Transport(failure) if format!("{failure:?}") == expected),
        "{error:?}"
    );
}

#[test]
fn delete_interaction_skips_the_proxy_check_for_a_supplied_client() {
    let serving = serve(base::reply("200 OK", &[], "{}"), Duration::ZERO).unwrap();
    let fixture = Fixture::new();
    let supplied = BlockingClientBuilder::new().build().unwrap();
    let mut handler = InteractionsHttpHandler {
        config: &fixture,
        clients: HttpClients::new(
            base::policy(Verification::Enabled, None),
            base::proxy_policy(&[("HTTP_PROXY", "https://127.0.0.1:1")]),
        ),
        logging: Logging::default(),
        supplied: Some(supplied),
    };

    let output = handler
        .delete_interaction(&Call::new(serving.address).request())
        .unwrap();

    assert_eq!(output, "{}");
    serving.finish().unwrap();
}

#[rstest]
#[case::unsupported_scheme("https://127.0.0.1:1", "UnsupportedProxyScheme { scheme: \"https\" }")]
#[case::invalid_url("http://", "InvalidProxyUrl { name: \"http\" }")]
#[tokio::test]
async fn async_delete_interaction_refuses_a_proxy_it_cannot_use_instead_of_connecting_directly(
    #[case] proxy: &str,
    #[case] expected: &str,
) {
    let fixture = Fixture::new();
    let mut handler = InteractionsHttpHandler {
        config: &fixture,
        clients: HttpClients::new(
            base::policy(Verification::Enabled, None),
            base::proxy_policy(&[("HTTP_PROXY", proxy)]),
        ),
        logging: Logging::default(),
        supplied: None,
    };
    let refused = RefusedPort::bind().unwrap();

    let error = handler
        .async_delete_interaction(&Call::new(refused.address).request())
        .await
        .unwrap_err();

    assert!(
        matches!(&error, LifecycleError::Transport(failure) if format!("{failure:?}") == expected),
        "{error:?}"
    );
}

#[tokio::test]
async fn async_delete_interaction_skips_the_proxy_check_for_a_supplied_client() {
    let serving = serve(base::reply("200 OK", &[], "{}"), Duration::ZERO).unwrap();
    let fixture = Fixture::new();
    let supplied = base_builder().build().unwrap();
    let mut handler = InteractionsHttpHandler {
        config: &fixture,
        clients: HttpClients::new(
            base::policy(Verification::Enabled, None),
            base::proxy_policy(&[("HTTP_PROXY", "https://127.0.0.1:1")]),
        ),
        logging: Logging::default(),
        supplied: Some(supplied),
    };

    let output = handler
        .async_delete_interaction(&Call::new(serving.address).request())
        .await
        .unwrap();

    assert_eq!(output, "{}");
    serving.finish().unwrap();
}

#[tokio::test]
async fn async_delete_interaction_deletes_the_interaction_through_the_config() {
    let serving = serve(
        base::reply("200 OK", &[("x-request-id", "r1")], "{\"id\":\"int_1\"}"),
        Duration::ZERO,
    )
    .unwrap();
    let fixture = Fixture {
        headers: api_key_header(),
        ..Fixture::new()
    };
    let mut handler = async_handler(&fixture);

    let output = handler
        .async_delete_interaction(&Call::new(serving.address).request())
        .await
        .unwrap();

    assert_eq!(output, "{\"id\":\"int_1\"}");
    let received = serving.finish().unwrap();
    assert!(
        received
            .head
            .starts_with("DELETE /v1beta/interactions/int_1 HTTP/1.1"),
        "{}",
        received.head
    );
    assert!(received.body.is_empty(), "{}", received.body);
    assert_eq!(
        fixture.calls(),
        vec![
            "access|1".to_owned(),
            "environment||0|1".to_owned(),
            "delete_request|int_1|1|1".to_owned(),
            "delete_response|200|int_1|int_1|r1".to_owned(),
        ]
    );
    assert_eq!(handler.logging.pre_call.as_ref().unwrap().input, "int_1");
}

#[tokio::test]
async fn async_delete_interaction_builds_for_the_provider_its_caller_names() {
    let serving = serve(base::reply("200 OK", &[], "{}"), Duration::ZERO).unwrap();
    let fixture = Fixture::new();
    let mut handler = async_handler(&fixture);
    let mut call = Call::new(serving.address);
    call.provider = ProviderId::Openai;

    let output = handler
        .async_delete_interaction(&call.request())
        .await
        .unwrap();

    assert_eq!(output, "{}");
    let providers: Vec<ProviderId> = handler
        .clients
        .async_clients
        .keys()
        .map(|key| key.provider)
        .collect();
    assert!(providers.contains(&ProviderId::Openai));
    assert!(!providers.contains(&ProviderId::Gemini));
    serving.finish().unwrap();
}

#[tokio::test]
async fn async_delete_interaction_turns_a_failing_status_into_the_error_class() {
    let serving = serve(
        base::reply("503 Service Unavailable", &[], "later"),
        Duration::ZERO,
    )
    .unwrap();
    let fixture = Fixture::new();
    let mut handler = async_handler(&fixture);

    let error = handler
        .async_delete_interaction(&Call::new(serving.address).request())
        .await
        .unwrap_err();

    assert!(matches!(
        error,
        LifecycleError::Provider(FixtureError::Refused(503))
    ));
    assert!(
        fixture
            .calls()
            .iter()
            .all(|call| !call.starts_with("delete_response|"))
    );
    serving.finish().unwrap();
}

#[tokio::test]
async fn async_delete_interaction_sends_the_given_timeout() {
    let serving = serve(base::reply("200 OK", &[], "{}"), Duration::from_millis(500)).unwrap();
    let fixture = Fixture::new();
    let mut handler = async_handler(&fixture);
    let mut call = Call::new(serving.address);
    call.timeout = Some(Duration::from_millis(50));
    call.request_timeout = Duration::from_secs(10);

    let error = handler
        .async_delete_interaction(&call.request())
        .await
        .unwrap_err();

    assert!(matches!(
        error,
        LifecycleError::Transport(RequestFailure::Transport(source)) if source.is_timeout()
    ));
    serving.finish().unwrap();
}

#[tokio::test]
async fn async_delete_interaction_falls_back_to_the_request_timeout() {
    let serving = serve(base::reply("200 OK", &[], "{}"), Duration::from_millis(500)).unwrap();
    let fixture = Fixture::new();
    let mut handler = async_handler(&fixture);
    let mut call = Call::new(serving.address);
    call.request_timeout = Duration::from_millis(50);

    let error = handler
        .async_delete_interaction(&call.request())
        .await
        .unwrap_err();

    assert!(matches!(
        error,
        LifecycleError::Transport(RequestFailure::Transport(source)) if source.is_timeout()
    ));
    serving.finish().unwrap();
}

#[tokio::test]
async fn async_delete_interaction_uses_a_supplied_client() {
    let serving = serve(base::reply("200 OK", &[], "{}"), Duration::ZERO).unwrap();
    let fixture = Fixture::new();
    let supplied = base_builder()
        .timeout(Duration::from_millis(20))
        .build()
        .unwrap();
    let mut handler = build_handler(&fixture, Some(supplied));

    let output = handler
        .async_delete_interaction(&Call::new(serving.address).request())
        .await
        .unwrap();

    assert_eq!(output, "{}");
    assert!(handler.clients.async_clients.is_empty());
    serving.finish().unwrap();
}

#[tokio::test]
async fn async_delete_interaction_builds_the_client_before_validating_headers() {
    let fixture = Fixture::new();
    let mut handler = async_handler(&fixture);
    let refused = RefusedPort::bind().unwrap();
    let mut call = Call::new(refused.address);
    call.params
        .insert("ssl_verify".to_owned(), JsonValue::Text("yes".to_owned()));

    let error = handler
        .async_delete_interaction(&call.request())
        .await
        .unwrap_err();

    assert!(matches!(
        error,
        LifecycleError::Client(ClientError::FieldType {
            field: "ssl_verify",
            ..
        })
    ));
    assert!(fixture.calls().is_empty());
}
