#![cfg(test)]

use std::time::Duration;

use betterlite_test_ports::refused_port::RefusedPort;
use rstest::rstest;
use secrecy::SecretString;

use super::AgentRequestError;
use super::create_async::async_create_agent;
use super::create_sync::create_agent;
use super::get_sync::get_agent;
use super::support::{
    self, Config, FixtureError, Recorder, caller_headers, clients, configured_headers, params_at,
};
use crate::interactions::base::tests::support as base;
use crate::interactions::base::{ClientError, RequestFailure};
use betterlite_http_fixture::server::serve;

#[test]
fn create_agent_posts_the_configured_request_and_returns_the_transform() {
    let serving = serve(
        base::reply("200 OK", &[], r#"{"id":"agent-1"}"#),
        Duration::ZERO,
    )
    .unwrap();
    let mut config = Config::for_address(serving.address);
    config.create_body = base::params(r#"{"name": "agent-1", "instructions": "hi"}"#);
    config.headers = configured_headers(&[
        ("content-type", "application/json"),
        ("x-goog-api-key", "key-1"),
    ]);
    let params = params_at(serving.address);
    let mut request = support::create_request("agent-1", &params);
    request.extra_headers = caller_headers(&[("x-caller", "c1")]);
    request.timeout = Some(Duration::from_secs(1));
    let mut clients = clients();
    let mut logging = Recorder::default();
    let output = create_agent(&config, &mut clients, &mut logging, None, &request).unwrap();
    assert_eq!(output, r#"agent-1|200|{"id":"agent-1"}"#);
    assert_eq!(
        config.calls(),
        vec![
            "environment|1|1".to_owned(),
            format!("create_url|http://{}", serving.address),
            "create_request|agent-1".to_owned(),
        ]
    );
    let sent = serving.finish().unwrap();
    let head = &sent.head;
    assert!(head.starts_with("POST /v1beta/agents HTTP/1.1"), "{head}");
    assert!(head.contains("x-goog-api-key: key-1\r\n"), "{head}");
    assert!(
        head.contains("content-type: application/json\r\n"),
        "{head}"
    );
    assert_eq!(
        support::sent_body(&sent),
        base::params(r#"{"name": "agent-1", "instructions": "hi"}"#)
    );
}

#[test]
fn create_agent_logs_the_call_and_the_additional_arguments() {
    let serving = serve(base::reply("200 OK", &[], "{}"), Duration::ZERO).unwrap();
    let mut config = Config::for_address(serving.address);
    config.create_body = base::params(r#"{"name": "agent-1"}"#);
    let params = params_at(serving.address);
    let mut request = support::create_request("agent-1", &params);
    request.extra_headers = caller_headers(&[("x-caller", "c1")]);
    config
        .headers
        .insert("x-goog-api-key".to_owned(), SecretString::from("key-1"));
    let mut clients = clients();
    let mut logging = Recorder::default();

    create_agent(&config, &mut clients, &mut logging, None, &request).unwrap();

    let url = format!("http://{}/v1beta/agents", serving.address);
    assert_eq!(
        logging.calls(),
        vec![
            format!(r#"pre|agent-1||{url}|x-goog-api-key=key-1|{{"name":"agent-1"}}"#),
            r#"post|{}|{"name":"agent-1"}"#.to_owned(),
        ]
    );
    serving.finish().unwrap();
}

#[test]
fn create_agent_lets_extra_body_replace_the_transformed_body() {
    let serving = serve(base::reply("200 OK", &[], "{}"), Duration::ZERO).unwrap();
    let mut config = Config::for_address(serving.address);
    config.create_body = base::params(r#"{"name": "agent-1", "temperature": 0.5}"#);
    let params = params_at(serving.address);
    let mut request = support::create_request("agent-1", &params);
    request.extra_body = Some(base::params(r#"{"name": "agent-two", "new": true}"#));
    let mut clients = clients();
    let mut logging = Recorder::default();

    create_agent(&config, &mut clients, &mut logging, None, &request).unwrap();

    let sent = serving.finish().unwrap();
    assert_eq!(
        support::sent_body(&sent),
        base::params(r#"{"name": "agent-two", "temperature": 0.5, "new": true}"#)
    );
    let post = &logging.calls()[1];
    assert!(post.contains(r#""name":"agent-two""#), "{post}");
}

#[test]
fn create_agent_sends_the_callers_timeout() {
    let serving = serve(base::reply("200 OK", &[], "{}"), Duration::from_millis(200)).unwrap();
    let config = Config::for_address(serving.address);
    let params = params_at(serving.address);
    let mut request = support::create_request("agent-1", &params);
    request.timeout = Some(Duration::from_millis(20));
    let mut clients = clients();
    let mut logging = Recorder::default();

    let error = create_agent(&config, &mut clients, &mut logging, None, &request).unwrap_err();

    assert!(
        matches!(&error, AgentRequestError::Transport(RequestFailure::Transport(source)) if source.is_timeout()),
        "{error:?}"
    );
    assert!(
        logging
            .calls()
            .iter()
            .all(|call| !call.starts_with("post|"))
    );
    serving.finish().unwrap();
}

#[test]
fn create_agent_falls_back_to_the_request_timeout() {
    let serving = serve(base::reply("200 OK", &[], "{}"), Duration::from_millis(200)).unwrap();
    let config = Config::for_address(serving.address);
    let params = params_at(serving.address);
    let mut request = support::create_request("agent-1", &params);
    request.request_timeout = Duration::from_millis(20);
    let mut clients = clients();
    let mut logging = Recorder::default();

    let error = create_agent(&config, &mut clients, &mut logging, None, &request).unwrap_err();

    assert!(
        matches!(&error, AgentRequestError::Transport(RequestFailure::Transport(source)) if source.is_timeout()),
        "{error:?}"
    );
    serving.finish().unwrap();
}

#[test]
fn create_agent_converts_a_failing_status_through_the_config() {
    let serving = serve(
        base::reply(
            "429 Too Many Requests",
            &[("retry-after", "1")],
            "slow down",
        ),
        Duration::ZERO,
    )
    .unwrap();
    let config = Config::for_address(serving.address);
    let params = params_at(serving.address);
    let request = support::create_request("agent-1", &params);
    let mut clients = clients();
    let mut logging = Recorder::default();
    let error = create_agent(&config, &mut clients, &mut logging, None, &request).unwrap_err();
    assert!(
        matches!(
            &error,
            AgentRequestError::Provider(FixtureError::Refused(429))
        ),
        "{error:?}"
    );
    assert_eq!(
        config.calls(),
        vec![
            "environment|0|1".to_owned(),
            format!("create_url|http://{}", serving.address),
            "create_request|agent-1".to_owned(),
            "error|429|slow down|3".to_owned(),
        ]
    );
    assert!(
        logging
            .calls()
            .iter()
            .all(|call| !call.starts_with("post|"))
    );
    serving.finish().unwrap();
}

#[test]
fn create_agent_reports_a_redirect_status_as_an_error() {
    let serving = serve(
        base::reply(
            "302 Found",
            &[("location", "http://elsewhere.invalid/agents")],
            "",
        ),
        Duration::ZERO,
    )
    .unwrap();
    let config = Config::for_address(serving.address);
    let params = params_at(serving.address);
    let request = support::create_request("agent-1", &params);
    let mut clients = clients();
    let mut logging = Recorder::default();

    let error = create_agent(&config, &mut clients, &mut logging, None, &request).unwrap_err();

    assert!(
        matches!(
            &error,
            AgentRequestError::Provider(FixtureError::Refused(302))
        ),
        "{error:?}"
    );
    serving.finish().unwrap();
}

#[test]
fn create_agent_builds_the_client_before_a_failing_environment() {
    let refused = RefusedPort::bind().unwrap();
    let mut config = Config::for_address(refused.address);
    config.refuse_environment = true;
    let params = params_at(refused.address);
    let request = support::create_request("agent-1", &params);
    let mut clients = clients();
    let mut logging = Recorder::default();

    let error = create_agent(&config, &mut clients, &mut logging, None, &request).unwrap_err();

    assert!(
        matches!(
            &error,
            AgentRequestError::Provider(FixtureError::Environment)
        ),
        "{error:?}"
    );
    assert_eq!(config.calls(), vec!["environment|0|1".to_owned()]);
    assert!(logging.calls().is_empty());
    assert_eq!(clients.sync_clients.len(), 1);
}

#[test]
fn create_agent_reports_a_non_string_api_base() {
    let refused = RefusedPort::bind().unwrap();
    let config = Config::for_address(refused.address);
    let params = base::params(r#"{"api_base": 7}"#);
    let request = support::create_request("agent-1", &params);
    let mut clients = clients();
    let mut logging = Recorder::default();

    let error = create_agent(&config, &mut clients, &mut logging, None, &request).unwrap_err();

    assert!(
        matches!(
            &error,
            AgentRequestError::Parameters(ClientError::FieldType {
                field: "api_base",
                ..
            })
        ),
        "{error:?}"
    );
    assert!(config.calls().is_empty());
    assert_eq!(clients.sync_clients.len(), 1);
}

#[test]
fn create_agent_replaces_bytes_that_are_not_text() {
    let mut answer = b"HTTP/1.1 200 OK\r\ncontent-length: 3\r\nconnection: close\r\n\r\n".to_vec();
    answer.extend_from_slice(b"a\xffb");
    let serving = serve(answer, Duration::ZERO).unwrap();
    let config = Config::for_address(serving.address);
    let params = params_at(serving.address);
    let request = support::create_request("agent-1", &params);
    let mut clients = clients();
    let mut logging = Recorder::default();

    create_agent(&config, &mut clients, &mut logging, None, &request).unwrap();

    assert_eq!(logging.calls()[1], "post|a\u{FFFD}b|{}");
    serving.finish().unwrap();
}

#[test]
fn create_agent_replaces_bytes_in_a_failing_status_body() {
    let mut answer =
        b"HTTP/1.1 429 Too Many Requests\r\ncontent-length: 5\r\nconnection: close\r\n\r\n"
            .to_vec();
    answer.extend_from_slice(b"bad \xff");
    let serving = serve(answer, Duration::ZERO).unwrap();
    let config = Config::for_address(serving.address);
    let params = params_at(serving.address);
    let request = support::create_request("agent-1", &params);
    let mut clients = clients();
    let mut logging = Recorder::default();

    let error = create_agent(&config, &mut clients, &mut logging, None, &request).unwrap_err();

    assert!(
        matches!(
            &error,
            AgentRequestError::Provider(FixtureError::Refused(429))
        ),
        "{error:?}"
    );
    assert!(
        config
            .calls()
            .iter()
            .any(|call| call.starts_with("error|429|bad \u{FFFD}|")),
        "{:?}",
        config.calls()
    );
    serving.finish().unwrap();
}

#[test]
fn get_agent_replaces_bytes_that_are_not_text() {
    let mut answer = b"HTTP/1.1 200 OK\r\ncontent-length: 3\r\nconnection: close\r\n\r\n".to_vec();
    answer.extend_from_slice(b"a\xffb");
    let serving = serve(answer, Duration::ZERO).unwrap();
    let config = Config::for_address(serving.address);
    let params = params_at(serving.address);
    let request = support::get_request("agent-1", &params);
    let mut clients = clients();
    let mut logging = Recorder::default();

    get_agent(&config, &mut clients, &mut logging, None, &request).unwrap();

    assert_eq!(logging.calls()[1], "post|a\u{FFFD}b|-");
    serving.finish().unwrap();
}

#[rstest]
#[case::absent("{}")]
#[case::null(r#"{"api_base": null}"#)]
fn create_agent_passes_an_empty_api_base_to_the_url_transform(#[case] params_text: &str) {
    let serving = serve(base::reply("200 OK", &[], "{}"), Duration::ZERO).unwrap();
    let config = Config::for_address(serving.address);
    let params = base::params(params_text);
    let request = support::create_request("agent-1", &params);
    let mut clients = clients();
    let mut logging = Recorder::default();

    create_agent(&config, &mut clients, &mut logging, None, &request).unwrap();

    let calls = config.calls();
    assert!(
        calls.iter().any(|call| call.as_str() == "create_url|"),
        "{calls:?}"
    );
    serving.finish().unwrap();
}

#[tokio::test]
async fn async_create_agent_posts_the_configured_request_and_returns_the_transform() {
    let serving = serve(
        base::reply("200 OK", &[], r#"{"id":"agent-1"}"#),
        Duration::ZERO,
    )
    .unwrap();
    let mut config = Config::for_address(serving.address);
    config.create_body = base::params(r#"{"name": "agent-1"}"#);
    config
        .headers
        .insert("x-goog-api-key".to_owned(), SecretString::from("key-1"));
    let params = params_at(serving.address);
    let request = support::create_request("agent-1", &params);
    let mut clients = clients();
    let mut logging = Recorder::default();

    let output = async_create_agent(&config, &mut clients, &mut logging, None, &request)
        .await
        .unwrap();

    assert_eq!(output, r#"agent-1|200|{"id":"agent-1"}"#);
    let sent = serving.finish().unwrap();
    assert!(
        sent.head.starts_with("POST /v1beta/agents HTTP/1.1"),
        "{}",
        sent.head
    );
    assert!(
        sent.head.contains("x-goog-api-key: key-1\r\n"),
        "{}",
        sent.head
    );
    assert_eq!(
        support::sent_body(&sent),
        base::params(r#"{"name": "agent-1"}"#)
    );
}

#[tokio::test]
async fn async_create_agent_lets_extra_body_replace_the_transformed_body() {
    let serving = serve(base::reply("200 OK", &[], "{}"), Duration::ZERO).unwrap();
    let mut config = Config::for_address(serving.address);
    config.create_body = base::params(r#"{"name": "agent-1"}"#);
    let params = params_at(serving.address);
    let mut request = support::create_request("agent-1", &params);
    request.extra_body = Some(base::params(r#"{"name": "agent-two"}"#));
    let mut clients = clients();
    let mut logging = Recorder::default();

    async_create_agent(&config, &mut clients, &mut logging, None, &request)
        .await
        .unwrap();

    let sent = serving.finish().unwrap();
    assert_eq!(
        support::sent_body(&sent),
        base::params(r#"{"name": "agent-two"}"#)
    );
}

#[tokio::test]
async fn async_create_agent_sends_the_callers_timeout() {
    let serving = serve(base::reply("200 OK", &[], "{}"), Duration::from_millis(200)).unwrap();
    let config = Config::for_address(serving.address);
    let params = params_at(serving.address);
    let mut request = support::create_request("agent-1", &params);
    request.timeout = Some(Duration::from_millis(20));
    let mut clients = clients();
    let mut logging = Recorder::default();

    let error = async_create_agent(&config, &mut clients, &mut logging, None, &request)
        .await
        .unwrap_err();

    assert!(
        matches!(&error, AgentRequestError::Transport(RequestFailure::Transport(source)) if source.is_timeout()),
        "{error:?}"
    );
    serving.finish().unwrap();
}

#[tokio::test]
async fn async_create_agent_falls_back_to_the_request_timeout() {
    let serving = serve(base::reply("200 OK", &[], "{}"), Duration::from_millis(200)).unwrap();
    let config = Config::for_address(serving.address);
    let params = params_at(serving.address);
    let mut request = support::create_request("agent-1", &params);
    request.request_timeout = Duration::from_millis(20);
    let mut clients = clients();
    let mut logging = Recorder::default();

    let error = async_create_agent(&config, &mut clients, &mut logging, None, &request)
        .await
        .unwrap_err();

    assert!(
        matches!(&error, AgentRequestError::Transport(RequestFailure::Transport(source)) if source.is_timeout()),
        "{error:?}"
    );
    serving.finish().unwrap();
}

#[tokio::test]
async fn async_create_agent_converts_a_failing_status_through_the_config() {
    let serving = serve(
        base::reply("500 Internal Server Error", &[], "boom"),
        Duration::ZERO,
    )
    .unwrap();
    let config = Config::for_address(serving.address);
    let params = params_at(serving.address);
    let request = support::create_request("agent-1", &params);
    let mut clients = clients();
    let mut logging = Recorder::default();

    let error = async_create_agent(&config, &mut clients, &mut logging, None, &request)
        .await
        .unwrap_err();

    assert!(
        matches!(
            &error,
            AgentRequestError::Provider(FixtureError::Refused(500))
        ),
        "{error:?}"
    );
    assert!(
        logging
            .calls()
            .iter()
            .all(|call| !call.starts_with("post|"))
    );
    serving.finish().unwrap();
}

#[tokio::test]
async fn async_create_agent_builds_the_client_before_a_failing_environment() {
    let refused = RefusedPort::bind().unwrap();
    let mut config = Config::for_address(refused.address);
    config.refuse_environment = true;
    let params = params_at(refused.address);
    let request = support::create_request("agent-1", &params);
    let mut clients = clients();
    let mut logging = Recorder::default();

    let error = async_create_agent(&config, &mut clients, &mut logging, None, &request)
        .await
        .unwrap_err();

    assert!(
        matches!(
            &error,
            AgentRequestError::Provider(FixtureError::Environment)
        ),
        "{error:?}"
    );
    assert_eq!(config.calls(), vec!["environment|0|1".to_owned()]);
    assert!(logging.calls().is_empty());
    assert_eq!(clients.async_clients.len(), 1);
}
