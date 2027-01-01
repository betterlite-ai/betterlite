#![cfg(test)]
use crate::api::resource_sdk_settings::live_chains::fixtures::environment_only;
use crate::dispatch::tests::support::deployment;
use crate::operation::text_completion::TextCompletionCallInput;
use crate::xai_mistral::fim as codestral_fim;
use betterlite_config::sections::codestral_credentials::Settings;
use betterlite_http_fixture::{reply::reply, server::serve};
use betterlite_openai::text_completion_request::CompletionRequest;
use rstest::rstest;
use std::time::Duration;

use super::{fim_prompts, finish_server, proxied_client};

const WIRE: &str = r#"{"id":"cmpl-fixed","created":42,"choices":[{"index":0,"message":{"content":"hi"},"finish_reason":"stop"}]}"#;

// main.py hands the Codestral handler no user headers, so request extra_headers never replace the bearer
#[tokio::test]
async fn fim_ignores_request_extra_headers_and_uses_the_configured_key() {
    let server = serve(
        reply("200 OK", &[("content-type", "application/json")], WIRE),
        Duration::ZERO,
    )
    .unwrap();
    let mut target = deployment("id", Duration::from_secs(8));
    target.api_base = format!("http://{}/fill", server.address);
    let input = CompletionRequest::parse(
        br#"{"prompt":"before","extra_headers":{"Authorization":"Bearer evil"}}"#,
    )
    .unwrap();
    let call = TextCompletionCallInput {
        deployment: target,
        request: &input,
        logging: None,
    };
    codestral_fim(
        &call,
        "codestral-latest",
        proxied_client(),
        &fim_prompts(),
        (&Settings::default(), &environment_only(&[])),
    )
    .await
    .unwrap();
    let sent = finish_server(server).await;
    assert!(sent.head.contains("Bearer configured-key"));
    assert!(!sent.head.contains("evil"));
}

// the body's timeout replaces the deployment's, so a short one fails while the deployment's would wait
#[tokio::test]
async fn fim_uses_the_request_timeout_over_the_deployment() {
    let server = serve(
        reply("200 OK", &[("content-type", "application/json")], WIRE),
        Duration::from_millis(500),
    )
    .unwrap();
    let mut target = deployment("id", Duration::from_secs(8));
    target.api_base = format!("http://{}/fill", server.address);
    let input = CompletionRequest::parse(br#"{"prompt":"before","timeout":0.05}"#).unwrap();
    let call = TextCompletionCallInput {
        deployment: target,
        request: &input,
        logging: None,
    };
    let Err(error) = codestral_fim(
        &call,
        "codestral-latest",
        proxied_client(),
        &fim_prompts(),
        (&Settings::default(), &environment_only(&[])),
    )
    .await
    else {
        panic!("expected a timeout")
    };
    assert_eq!(error.status, 500);
    finish_server(server).await;
}

#[tokio::test]
async fn fim_request_timeout_can_extend_the_deployment_timeout() {
    let server = serve(
        reply("200 OK", &[("content-type", "application/json")], WIRE),
        Duration::from_millis(500),
    )
    .unwrap();
    let mut target = deployment("id", Duration::from_millis(40));
    target.api_base = format!("http://{}/fill", server.address);
    let input = CompletionRequest::parse(br#"{"prompt":"before","timeout":2.0}"#).unwrap();
    let call = TextCompletionCallInput {
        deployment: target,
        request: &input,
        logging: None,
    };
    codestral_fim(
        &call,
        "codestral-latest",
        proxied_client(),
        &fim_prompts(),
        (&Settings::default(), &environment_only(&[])),
    )
    .await
    .unwrap();
    finish_server(server).await;
}

#[rstest]
#[case::negative("-1")]
#[case::overflow("1e30")]
#[tokio::test]
async fn fim_rejects_timeouts_outside_duration_range(#[case] timeout: &str) {
    let body = format!(r#"{{"prompt":"before","timeout":{timeout}}}"#);
    let input = CompletionRequest::parse(body.as_bytes()).unwrap();
    let call = TextCompletionCallInput {
        deployment: deployment("id", Duration::from_secs(8)),
        request: &input,
        logging: None,
    };
    let Err(error) = codestral_fim(
        &call,
        "codestral-latest",
        proxied_client(),
        &fim_prompts(),
        (&Settings::default(), &environment_only(&[])),
    )
    .await
    else {
        panic!("expected invalid timeout")
    };
    assert_eq!(error.status, 400);
    assert!(error.error_type.is_none());
    assert!(error.param.is_none());
    assert!(error.message.starts_with("invalid timeout:"));
}
