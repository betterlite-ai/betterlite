use std::collections::BTreeMap;
use std::sync::Arc;

use super::harness::{Harness, capture_logs};
use super::support::*;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::post_call_hooks::headers::response_headers_hook;

#[tokio::test]
async fn post_call_response_headers_merge_with_later_callbacks_winning() {
    let harness = Harness::new(Vec::new());
    let log = Arc::clone(&harness.log);
    let mut first = fake("First", None, &log);
    first.overrides = overrides(Surface::Headers(false));
    first.headers = HeaderAnswer::Map(headers(&[("x", "one"), ("only", "first")]));
    let mut second = fake("Second", None, &log);
    second.overrides = overrides(Surface::Headers(false));
    second.headers = HeaderAnswer::Map(headers(&[("x", "two")]));
    let mut third = fake("Third", None, &log);
    third.headers = HeaderAnswer::Map(headers(&[("y", "three")]));
    let fakes = [Arc::new(first), Arc::new(second), Arc::new(third)];
    let capabilities = capabilities(&callbacks(&fakes));
    let data = map(r#"{"metadata":{}}"#);
    let merged = response_headers_hook(
        &data,
        &auth(),
        &value(r#"{"id":"call_1"}"#),
        None,
        &capabilities,
    )
    .await;
    assert_eq!(merged, headers(&[("only", "first"), ("x", "two")]));
    assert!(fakes[2].headers_seen().is_empty());
}

#[tokio::test]
async fn post_call_response_headers_pass_call_info_only_to_accepting_callbacks() {
    let harness = Harness::new(Vec::new());
    let log = Arc::clone(&harness.log);
    let mut accepting = fake("Accepting", None, &log);
    accepting.overrides = overrides(Surface::Headers(true));
    accepting.headers = HeaderAnswer::Map(BTreeMap::new());
    let mut plain = fake("Plain", None, &log);
    plain.overrides = overrides(Surface::Headers(false));
    plain.headers = HeaderAnswer::Map(BTreeMap::new());
    let fakes = [Arc::new(accepting), Arc::new(plain)];
    let capabilities = capabilities(&callbacks(&fakes));
    let request_headers = headers(&[("x-request", "1")]);
    let data = map(
        r#"{"metadata":{"model_info":{"id":"m1"}},"litellm_metadata":{"model_info":{"id":"m2"}}}"#,
    );
    let response = value(
        r#"{"_hidden_params":{"custom_llm_provider":"openai","api_base":"https://api","model_id":"mid"},"custom_llm_provider":"fallback"}"#,
    );
    response_headers_hook(
        &data,
        &auth(),
        &response,
        Some(&request_headers),
        &capabilities,
    )
    .await;
    let seen = fakes[0].headers_seen();
    let info = seen[0].call_info.clone().unwrap();
    assert_eq!(info.custom_llm_provider.as_deref(), Some("openai"));
    assert_eq!(info.api_base.as_deref(), Some("https://api"));
    assert_eq!(info.model_id.as_deref(), Some("mid"));
    assert_eq!(info.model_info, Some(map(r#"{"id":"m1"}"#)));
    assert_eq!(seen[0].request_headers, Some(request_headers));
    assert!(fakes[1].headers_seen()[0].call_info.is_none());
}

#[tokio::test]
async fn post_call_response_headers_read_the_provider_from_the_top_level_without_hidden_params() {
    let harness = Harness::new(Vec::new());
    let log = Arc::clone(&harness.log);
    let mut accepting = fake("Accepting", None, &log);
    accepting.overrides = overrides(Surface::Headers(true));
    accepting.headers = HeaderAnswer::Map(BTreeMap::new());
    let fakes = [Arc::new(accepting)];
    let capabilities = capabilities(&callbacks(&fakes));
    let data = map(r#"{"litellm_metadata":{"model_info":{"id":"m2"}}}"#);
    let response = value(r#"{"custom_llm_provider":"fallback"}"#);
    response_headers_hook(&data, &auth(), &response, None, &capabilities).await;
    let info = fakes[0].headers_seen()[0].call_info.clone().unwrap();
    assert_eq!(info.custom_llm_provider.as_deref(), Some("fallback"));
    assert_eq!(info.api_base, None);
    assert_eq!(info.model_id, None);
    assert_eq!(info.model_info, Some(map(r#"{"id":"m2"}"#)));
}

#[tokio::test]
async fn post_call_response_headers_stop_after_an_error_and_keep_the_merged_map() {
    let harness = Harness::new(Vec::new());
    let log = Arc::clone(&harness.log);
    let mut first = fake("First", None, &log);
    first.overrides = overrides(Surface::Headers(false));
    first.headers = HeaderAnswer::Map(headers(&[("x", "one")]));
    let mut broken = fake("Broken", None, &log);
    broken.overrides = overrides(Surface::Headers(false));
    broken.headers = HeaderAnswer::Fail(ProxyHookError::Other("boom".to_owned()));
    let mut third = fake("Third", None, &log);
    third.overrides = overrides(Surface::Headers(false));
    third.headers = HeaderAnswer::Map(headers(&[("y", "three")]));
    let fakes = [Arc::new(first), Arc::new(broken), Arc::new(third)];
    let capabilities = capabilities(&callbacks(&fakes));
    let data = map(r#"{"metadata":{}}"#);
    let (captured, guard) = capture_logs();
    let merged = response_headers_hook(
        &data,
        &auth(),
        &value(r#"{"id":"call_1"}"#),
        None,
        &capabilities,
    )
    .await;
    drop(guard);
    assert_eq!(merged, headers(&[("x", "one")]));
    assert!(fakes[2].headers_seen().is_empty());
    assert!(
        captured
            .contents()
            .contains("Error in post_call_response_headers_hook: boom"),
        "{}",
        captured.contents()
    );
}

#[tokio::test]
async fn post_call_response_headers_return_nothing_without_a_header_override() {
    let harness = Harness::new(Vec::new());
    let log = Arc::clone(&harness.log);
    let mut plain = fake("Plain", None, &log);
    plain.headers = HeaderAnswer::Map(headers(&[("x", "one")]));
    let fakes = [Arc::new(plain)];
    let capabilities = capabilities(&callbacks(&fakes));
    let data = map(r#"{"metadata":{}}"#);
    let response = value(r#"{"id":"call_1"}"#);
    let merged = response_headers_hook(&data, &auth(), &response, None, &capabilities).await;
    assert!(merged.is_empty());
    let flagged = with_header_flag(&fakes);
    let second = response_headers_hook(&data, &auth(), &response, None, &flagged).await;
    assert!(second.is_empty());
    assert!(fakes[0].headers_seen().is_empty());
}
