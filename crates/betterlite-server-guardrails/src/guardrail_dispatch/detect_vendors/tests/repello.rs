use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_core::guardrails::streaming_rewrite::traits::UserApiKey;
use betterlite_guardrails::guardrail_message_scope::Object;

use super::fixtures;
use super::test_ports::{env_ports, key, live_vendor, live_with};
use super::vendor_support::{
    CHAT_DATA, CHAT_RESULT, STREAM_DATA, applied_guardrails, chunk_items, detail_text,
    http_failure, http_plain_failure, object, other_failure, run_pre, run_stream, value,
};

const REPELLO_ALLOW: &str = r#"{"verdict":"passed"}"#;
const REPELLO_FLAGGED: &str = r#"{"verdict":"flagged"}"#;
const REPELLO_BLOCK: &str = r#"{"verdict":"blocked","policies_violated":[{"policy_name":"pii","action_taken":"block","details":{"score":0.9}}]}"#;
const REPELLO_BLOCK_BARE: &str = r#"{"verdict":"blocked"}"#;

fn repello_params(base: &str, extra: &str) -> String {
    format!(
        r#"{{"guardrail":"repelloai","mode":["pre_call","post_call"],"default_on":true,"api_key":"repello-key","api_base":"{base}","asset_id":"asset-1"{extra}}}"#
    )
}

fn chat_data() -> Object {
    object(CHAT_DATA)
}

#[tokio::test]
async fn detect_repello_pre_call_allows_and_records_applied() {
    let fixture = fixtures::serve_repello(200, REPELLO_ALLOW).await;
    let (live, _) = live_vendor("repello-pre-allow", &repello_params(&fixture.base, "")).await;
    let mut data = chat_data();
    let returned = run_pre(&live, &key("{}"), &mut data, "completion")
        .await
        .unwrap();
    assert_eq!(
        applied_guardrails(&returned),
        vec!["guard-repello-pre-allow"]
    );
    let requests = fixture.recorded();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/analyze/prompt");
    assert_eq!(requests[0].header("x-api-key"), Some("repello-key"));
    assert_eq!(
        object(&requests[0].body),
        object(r#"{"asset_id":"asset-1","scan_data":{"prompt":"hello"}}"#)
    );
}

#[tokio::test]
async fn detect_repello_pre_call_allows_flagged_verdict() {
    let fixture = fixtures::serve_repello(200, REPELLO_FLAGGED).await;
    let (live, _) = live_vendor("repello-pre-flagged", &repello_params(&fixture.base, "")).await;
    let mut data = chat_data();
    let returned = run_pre(&live, &key("{}"), &mut data, "completion")
        .await
        .unwrap();
    assert_eq!(
        applied_guardrails(&returned),
        vec!["guard-repello-pre-flagged"]
    );
    assert_eq!(fixture.requests(), 1);
}

#[tokio::test]
async fn detect_repello_pre_call_blocks_with_formatted_policies() {
    let fixture = fixtures::serve_repello(200, REPELLO_BLOCK).await;
    let (live, _) = live_vendor("repello-pre-block", &repello_params(&fixture.base, "")).await;
    let mut data = chat_data();
    let (status, detail) =
        http_plain_failure(run_pre(&live, &key("{}"), &mut data, "completion").await);
    assert_eq!(status, 400);
    assert_eq!(
        detail,
        "Blocked by RepelloAI Argus guardrail. Policies violated: pii (action: block, score: 0.9)."
    );

    let bare = fixtures::serve_repello(200, REPELLO_BLOCK_BARE).await;
    let (live, _) = live_vendor("repello-pre-bare", &repello_params(&bare.base, "")).await;
    let mut data = chat_data();
    let (status, detail) =
        http_plain_failure(run_pre(&live, &key("{}"), &mut data, "completion").await);
    assert_eq!(status, 400);
    assert_eq!(detail, "Blocked by RepelloAI Argus guardrail.");

    let unknown = fixtures::serve_repello(200, r#"{"verdict":"surprising"}"#).await;
    let (live, _) = live_vendor("repello-pre-unknown", &repello_params(&unknown.base, "")).await;
    let mut data = chat_data();
    let (status, detail) =
        http_plain_failure(run_pre(&live, &key("{}"), &mut data, "completion").await);
    assert_eq!(status, 400);
    assert_eq!(detail, "Blocked by RepelloAI Argus guardrail.");
}

#[tokio::test]
async fn detect_repello_pre_call_maps_config_and_transient_errors() {
    let config = fixtures::serve_repello(401, "{}").await;
    let (live, _) = live_vendor("repello-config", &repello_params(&config.base, "")).await;
    let mut data = chat_data();
    let (status, detail) = http_failure(run_pre(&live, &key("{}"), &mut data, "completion").await);
    assert_eq!(status, 500);
    assert_eq!(
        detail_text(&detail, "error"),
        Some("RepelloAI Argus guardrail is misconfigured")
    );
    assert_eq!(
        detail.get("status_code"),
        Some(&GuardrailValue::UnsignedInteger(401))
    );
    assert_eq!(
        detail_text(&detail, "error_type"),
        Some("repelloai_guardrail_is_misconfigured")
    );

    let transient = fixtures::serve_repello(502, "{}").await;
    let (live, _) = live_vendor("repello-transient", &repello_params(&transient.base, "")).await;
    let mut data = chat_data();
    let (status, detail) = http_failure(run_pre(&live, &key("{}"), &mut data, "completion").await);
    assert_eq!(status, 500);
    assert_eq!(
        detail_text(&detail, "error"),
        Some("RepelloAI Argus guardrail unreachable")
    );
    assert_eq!(
        detail_text(&detail, "error_type"),
        Some("repelloai_guardrail_unreachable")
    );
    assert!(!detail.contains_key("status_code"));
}

#[tokio::test]
async fn detect_repello_pre_call_maps_invalid_json_error() {
    let invalid = fixtures::serve_repello(200, "not json").await;
    let (live, _) = live_vendor("repello-invalid", &repello_params(&invalid.base, "")).await;
    let mut data = chat_data();
    let (status, detail) = http_failure(run_pre(&live, &key("{}"), &mut data, "completion").await);
    assert_eq!(status, 500);
    assert_eq!(
        detail_text(&detail, "error"),
        Some("RepelloAI Argus guardrail returned invalid JSON")
    );
    assert_eq!(
        detail.get("status_code"),
        Some(&GuardrailValue::UnsignedInteger(200))
    );
    assert_eq!(
        detail_text(&detail, "error_type"),
        Some("repelloai_guardrail_returned_invalid_json")
    );
}

#[tokio::test]
async fn detect_repello_fail_open_allows_transient_failure() {
    let fixture = fixtures::serve_repello(502, "{}").await;
    let (live, _) = live_vendor(
        "repello-open",
        &repello_params(&fixture.base, r#","unreachable_fallback":"fail_open""#),
    )
    .await;
    let mut data = chat_data();
    let returned = run_pre(&live, &key("{}"), &mut data, "completion")
        .await
        .unwrap();
    assert_eq!(applied_guardrails(&returned), vec!["guard-repello-open"]);
    assert_eq!(fixture.requests(), 1);
}

#[tokio::test]
async fn detect_repello_gate_off_skips_requests() {
    let fixture = fixtures::serve_repello(200, REPELLO_BLOCK).await;
    let gated = format!(
        r#"{{"guardrail":"repelloai","mode":["pre_call","post_call"],"default_on":false,"api_key":"repello-key","api_base":"{}","asset_id":"asset-1"}}"#,
        fixture.base
    );
    let (gated_live, _) = live_vendor("repello-gated", &gated).await;
    let mut data = chat_data();
    let returned = run_pre(&gated_live, &key("{}"), &mut data, "completion")
        .await
        .unwrap();
    assert_eq!(returned, data);
    let mut response = value(CHAT_RESULT);
    let post = gated_live
        .post_call_success(Some(&key("{}")), &mut data, Some(&mut response))
        .await
        .unwrap();
    assert_eq!(post, None);
    assert_eq!(fixture.requests(), 0);
}

#[tokio::test]
async fn detect_repello_missing_text_skips_requests() {
    let fixture = fixtures::serve_repello(200, REPELLO_BLOCK).await;
    let (live, _) = live_vendor("repello-notext", &repello_params(&fixture.base, "")).await;
    let mut data = object(r#"{"model":"gpt"}"#);
    let returned = run_pre(&live, &key("{}"), &mut data, "completion")
        .await
        .unwrap();
    assert!(returned.get("messages").is_none());
    let mut data = chat_data();
    let mut response = value(
        r#"{"id":"c1","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":""}}]}"#,
    );
    let post = live
        .post_call_success(Some(&key("{}")), &mut data, Some(&mut response))
        .await
        .unwrap();
    assert_eq!(post, None);
    let mut response = value(r#""not an object""#);
    let post = live
        .post_call_success(Some(&key("{}")), &mut data, Some(&mut response))
        .await
        .unwrap();
    assert_eq!(post, None);
    assert_eq!(fixture.requests(), 0);
}

#[tokio::test]
async fn detect_repello_post_call_scans_response_and_blocks() {
    let allow = fixtures::serve_repello(200, REPELLO_ALLOW).await;
    let (live, _) = live_vendor("repello-post-allow", &repello_params(&allow.base, "")).await;
    let mut data = chat_data();
    let mut response = value(CHAT_RESULT);
    let before = response.clone();
    let returned = live
        .post_call_success(Some(&key("{}")), &mut data, Some(&mut response))
        .await
        .unwrap();
    assert_eq!(returned, None);
    assert_eq!(response, before);
    assert_eq!(applied_guardrails(&data), vec!["guard-repello-post-allow"]);
    let requests = allow.recorded();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/analyze/response");
    assert_eq!(
        object(&requests[0].body),
        object(r#"{"asset_id":"asset-1","scan_data":{"response":"there"}}"#)
    );

    let block = fixtures::serve_repello(200, REPELLO_BLOCK).await;
    let (live, _) = live_vendor("repello-post-block", &repello_params(&block.base, "")).await;
    let mut data = chat_data();
    let mut response = value(CHAT_RESULT);
    let (status, detail) = http_plain_failure(
        live.post_call_success(Some(&key("{}")), &mut data, Some(&mut response))
            .await,
    );
    assert_eq!(status, 400);
    assert_eq!(
        detail,
        "Blocked by RepelloAI Argus guardrail. Policies violated: pii (action: block, score: 0.9)."
    );
}

#[tokio::test]
async fn detect_repello_streaming_scans_assembled_response_and_replays_chunks() {
    let fixture = fixtures::serve_repello(200, REPELLO_ALLOW).await;
    let (live, _) = live_vendor("repello-stream-allow", &repello_params(&fixture.base, "")).await;
    let stream_key = UserApiKey::new();
    let mut data = object(STREAM_DATA);
    let items = chunk_items();
    let (outcome, collected) = run_stream(&live, &stream_key, &mut data, items.clone()).await;
    outcome.unwrap();
    assert_eq!(collected, items);
    assert_eq!(
        applied_guardrails(&data),
        vec!["guard-repello-stream-allow"]
    );
    let requests = fixture.recorded();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/analyze/response");
    assert_eq!(
        object(&requests[0].body),
        object(r#"{"asset_id":"asset-1","scan_data":{"response":"hello"}}"#)
    );
}

#[tokio::test]
async fn detect_repello_streaming_blocks_flagged_output() {
    let fixture = fixtures::serve_repello(200, REPELLO_BLOCK).await;
    let (live, _) = live_vendor("repello-stream-block", &repello_params(&fixture.base, "")).await;
    let stream_key = UserApiKey::new();
    let mut data = object(STREAM_DATA);
    let (outcome, collected) = run_stream(&live, &stream_key, &mut data, chunk_items()).await;
    let message = other_failure(outcome);
    assert_eq!(message, "Blocked by RepelloAI Argus guardrail");
    assert!(collected.is_empty());
    assert_eq!(fixture.requests(), 1);
}

#[tokio::test]
async fn detect_repello_streaming_gate_off_relays_without_request() {
    let fixture = fixtures::serve_repello(200, REPELLO_BLOCK).await;
    let gated = format!(
        r#"{{"guardrail":"repelloai","mode":["pre_call","post_call"],"default_on":false,"api_key":"repello-key","api_base":"{}","asset_id":"asset-1"}}"#,
        fixture.base
    );
    let (live, _) = live_vendor("repello-stream-gated", &gated).await;
    let stream_key = UserApiKey::new();
    let mut data = object(STREAM_DATA);
    let items = chunk_items();
    let (outcome, collected) = run_stream(&live, &stream_key, &mut data, items.clone()).await;
    outcome.unwrap();
    assert_eq!(collected, items);
    assert_eq!(fixture.requests(), 0);
}

#[tokio::test]
async fn detect_repello_reads_api_key_and_base_from_environment() {
    let fixture = fixtures::serve_repello(200, REPELLO_ALLOW).await;
    let settings = env_ports(&[
        ("ARGUS_API_KEY", "argus-key"),
        ("REPELLOAI_API_BASE", &fixture.base),
    ]);
    let (live, _) = live_with(
        settings,
        "repello-env-a",
        r#"{"guardrail":"repelloai","mode":["pre_call"],"default_on":true,"asset_id":"asset-1"}"#,
    )
    .await;
    let mut data = chat_data();
    run_pre(&live, &key("{}"), &mut data, "completion")
        .await
        .unwrap();
    assert_eq!(fixture.recorded()[0].header("x-api-key"), Some("argus-key"));

    let fallback = env_ports(&[
        ("ARGUS_API_KEY", ""),
        ("REPELLOAI_API_KEY", "fallback-key"),
        ("REPELLOAI_API_BASE", &fixture.base),
    ]);
    let (live, _) = live_with(
        fallback,
        "repello-env-b",
        r#"{"guardrail":"repelloai","mode":["pre_call"],"default_on":true,"api_key":"","asset_id":"asset-1"}"#,
    )
    .await;
    let mut data = chat_data();
    run_pre(&live, &key("{}"), &mut data, "completion")
        .await
        .unwrap();
    assert_eq!(
        fixture.recorded()[1].header("x-api-key"),
        Some("fallback-key")
    );
}
