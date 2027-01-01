#![cfg(test)]

use rstest::rstest;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use super::encode_fields;
use axum::body::to_bytes;
use axum::http::StatusCode;
use betterlite_config::sections::settings::JsonValue;
use betterlite_http_fixture::{reply::reply, server::serve};
use tower::ServiceExt as _;

use crate::app::inference::evals::tests::capture;
use crate::routes::chat::call_hooks::tests::posted;
use crate::routes::embeddings::tests::router_logging_calls::routed_app;

#[tokio::test]
async fn public_text_header_order() {
    let answer = r#"{"id":"cmpl-1","object":"text_completion","created":1,"model":"upstream","choices":[{"text":"answer","index":0,"logprobs":null,"finish_reason":"stop"}]}"#;
    let response_bytes = reply("200 OK", &[("content-type", "application/json")], answer);
    let upstream = serve(response_bytes, Duration::ZERO).unwrap();
    let settings = "general_settings:\n  public_routes: ['/v1/completions']\n";
    let (app, _state, test) =
        routed_app("openai/gpt-3.5-turbo-instruct", upstream.address, settings).await;
    let body = r#"{"model":"routed","prompt":"original","extra_headers":{"x-scope":"first","X-Scope":"second"}}"#;
    let edited = r#"{"model":"routed","prompt":"edited prompt","extra_headers":{"x-scope":"edited","X-Scope":"second"}}"#;
    test.hooks
        .set_pre_call(Ok(Some(serde_json::from_str(edited).unwrap())));
    let response = app.oneshot(posted("/v1/completions", body)).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(status, StatusCode::OK, "{bytes:?}");
    let sent = capture(upstream).await.unwrap();
    let fields: JsonValue = serde_json::from_str(&sent.body).unwrap();
    assert_eq!(fields["prompt"], "edited prompt");
    let values: Vec<_> = sent
        .head
        .lines()
        .filter_map(|line| line.split_once(':'))
        .filter(|(name, _)| name.eq_ignore_ascii_case("x-scope"))
        .map(|(_, value)| value.trim())
        .collect();
    assert_eq!(values, ["edited", "second"]);
}

#[test]
fn edits_keep_only_surviving_names_in_their_original_positions() {
    let source = br#"{"headers":{"x-id":"a","discard":"old","X-Id":"b"},"provider_specific_header":[{"custom_llm_provider":"openai","extra_headers":{"x-scope":"a","X-Scope":"b"}}]}"#;
    let edited = r#"{"headers":{"X-Id":"2","x-id":"1","added":"3"},"provider_specific_header":[{"custom_llm_provider":"openai","extra_headers":{"X-Scope":"4","x-scope":"3"}}]}"#;
    let fields = serde_json::from_str(edited).unwrap();
    let encoded = encode_fields(source, fields).unwrap();
    let body = String::from_utf8(encoded).unwrap();
    assert!(body.contains(r#""headers":{"x-id":"1","X-Id":"2","added":"3"}"#));
    assert!(body.contains(r#""extra_headers":{"x-scope":"3","X-Scope":"4"}"#));
    assert!(!body.contains("discard"));
}

#[rstest]
#[case::removed(
    r#"[{"custom_llm_provider":"openai","extra_headers":{"X-Scope":"second","x-scope":"first"}}]"#
)]
#[case::inserted(r#"[{"custom_llm_provider":"azure","extra_headers":{"x-scope":"new"}},{"custom_llm_provider":"mistral","extra_headers":{"x-scope":"b","X-Scope":"a"}},{"custom_llm_provider":"openai","extra_headers":{"X-Scope":"second","x-scope":"first"}}]"#)]
#[case::reordered(r#"[{"custom_llm_provider":"openai","extra_headers":{"X-Scope":"second","x-scope":"first"}},{"custom_llm_provider":"mistral","extra_headers":{"x-scope":"b","X-Scope":"a"}}]"#)]
fn surviving_scope_keeps_its_header_order(#[case] edited: &str) {
    let source = include_bytes!("../../../../fuzz/corpus/completion_header_order/scopes");
    let raw = format!(r#"{{"provider_specific_header":{edited}}}"#);
    let fields = serde_json::from_str(&raw).unwrap();
    let encoded = encode_fields(source, fields).unwrap();
    let body = String::from_utf8(encoded).unwrap();
    assert!(
        body.contains(r#""extra_headers":{"x-scope":"first","X-Scope":"second"}"#),
        "{body}"
    );
    assert_eq!(
        body.contains(r#""extra_headers":{"X-Scope":"a","x-scope":"b"}"#),
        edited.contains("mistral")
    );
    assert_eq!(
        body.contains(r#""x-scope":"new""#),
        edited.contains("azure")
    );
}

#[rstest]
fn replays_the_completion_header_order_corpus(
    #[files("fuzz/corpus/completion_header_order/*")] path: PathBuf,
) {
    let bytes = fs::read(path).unwrap();
    let fields = serde_json::from_slice(&bytes).unwrap_or_default();
    let encoded = encode_fields(&bytes, fields).unwrap();
    assert!(
        serde_json::from_slice::<JsonValue>(&encoded)
            .unwrap()
            .is_object()
    );
}
