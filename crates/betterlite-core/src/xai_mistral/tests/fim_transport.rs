#![cfg(test)]
use crate::dispatch::tests::support::deployment;
use crate::operation::text_completion::TextCompletionCallInput;
use crate::xai_mistral::fim as codestral_fim;
use betterlite_config::sections::codestral_credentials::Settings;
use betterlite_http_fixture::{reply::reply, server::serve};
use betterlite_openai::text_completion_request::CompletionRequest;
use std::time::Duration;

use super::{edges::finish_delayed, fim_prompts, proxied_client};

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
    };
    codestral_fim(
        &call,
        "codestral-latest",
        proxied_client(),
        &fim_prompts(),
        &Settings::default(),
    )
    .await
    .unwrap();
    let sent = server.finish().unwrap();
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
    };
    let Err(error) = codestral_fim(
        &call,
        "codestral-latest",
        proxied_client(),
        &fim_prompts(),
        &Settings::default(),
    )
    .await
    else {
        panic!("expected a timeout")
    };
    assert_eq!(error.status, 500);
    finish_delayed(server).await;
}

#[tokio::test]
async fn fim_request_timeout_cannot_outlive_the_call_deadline() {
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
    };
    let Err(error) = codestral_fim(
        &call,
        "codestral-latest",
        proxied_client(),
        &fim_prompts(),
        &Settings::default(),
    )
    .await
    else {
        panic!("expected the caller deadline to bound the request")
    };
    assert_eq!(error.status, 500);
    finish_delayed(server).await;
}
