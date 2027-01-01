#![cfg(test)]

use super::gateway::{self, support};
use crate::anthropic_dispatch::AnthropicPrepared;
use crate::anthropic_dispatch::gateway::{call, logging};
use crate::operation::OperationError;
use crate::prepared::PreparedRequest;
use crate::prepared::tests::text_headers as fixture;
use betterlite_logging::exporter_options::redaction::REDACTED_TEXT;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_openai::text_completion_execution::http::headers::HeaderSecret;
use chrono::Utc;
use secrecy::SecretString;

#[tokio::test]
async fn buffered() {
    let mut harness = support::Harness::start(vec![gateway::buffered()]).await;
    let mut request = support::chat(&gateway::chat_body(""));
    fixture::supply(&mut request);
    let (prepared, _response) = support::upstream(&harness, request).await.unwrap();
    let PreparedRequest::Anthropic(retained) = prepared else {
        panic!("expected Anthropic")
    };
    fixture::private(&retained.chat.request);
    let requests = harness.requests().await;
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].header("x-trace"), Some("visible"));
    assert_eq!(requests[0].header("cookie"), Some("credential-sentinel"));
    fixture::clean(&requests[0].body);
}

fn stream_request(harness: &support::Harness) -> AnthropicPrepared {
    let mut request = support::stream(&gateway::chat_body(r#","stream":true"#));
    let mut supplied = fixture::supplied(&request);
    supplied.merged.insert(
        String::from("X-Mcp-Auth"),
        HeaderSecret(SecretString::from("mcp-sentinel")),
    );
    fixture::attach(&mut request, supplied);
    let (_provider, PreparedRequest::Anthropic(prepared)) = support::prepare(harness, &request)
    else {
        panic!("expected Anthropic")
    };
    prepared
}

// A failed stream open leaves the pre-call details intact for inspection.
#[tokio::test]
async fn pre_call_masks_caller_headers() {
    let mut answer = gateway::buffered();
    answer.status = 400;
    let mut harness = support::Harness::start(vec![answer]).await;
    let prepared = stream_request(&harness);
    let target = &harness.deployment;
    let runtime = target.anthropic.as_deref().unwrap();
    let (mut state, env) = logging::state(
        &logging::TracingSink,
        &runtime.redactor,
        &target.model,
        "headers",
        Utc::now().fixed_offset(),
    )
    .unwrap();
    let mut log = LogContext {
        state: &mut state,
        env: &env,
    };
    let result = call::execute_logged(&harness.client, &prepared, target, runtime, &mut log).await;
    assert!(matches!(result, Err(OperationError::Provider { response }) if response.status == 400));
    assert_masked(&state);
    let requests = harness.requests().await;
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].header("cookie"), Some("credential-sentinel"));
    assert_eq!(requests[0].header("x-mcp-auth"), Some("mcp-sentinel"));
    assert_eq!(requests[0].header("x-trace"), Some("visible"));
}

fn assert_masked(state: &LoggingState) {
    assert_eq!(
        state.model_call_details["log_event_type"],
        Json::Text("pre_api_call".to_owned())
    );
    let details = serde_json::to_string(&state.model_call_details).unwrap();
    assert!(!details.contains("credential-sentinel"));
    assert!(!details.contains("mcp-sentinel"));
    assert!(!details.contains("visible"));
    let Json::Object(args) = &state.model_call_details["additional_args"] else {
        panic!("missing pre-call arguments")
    };
    let Json::Object(headers) = &args["headers"] else {
        panic!("missing logged headers")
    };
    let masked = Json::Text(REDACTED_TEXT.to_owned());
    assert_eq!(headers["CoOkIe"], masked);
    assert_eq!(headers["X-Mcp-Auth"], masked);
    assert_eq!(headers["x-trace"], masked);
    assert_eq!(
        headers["anthropic-version"],
        Json::Text("2023-06-01".to_owned())
    );
}
