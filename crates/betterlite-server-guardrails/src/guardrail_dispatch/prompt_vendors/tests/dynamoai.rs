use betterlite_guardrails::guardrail_message_scope::StreamItem;
use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;
use betterlite_guardrails::guardrail_registry::classes::prompt_vendor_error::PromptVendorError;

use super::super::{MOD, POST, PRE, STREAM, overrides};
use super::fixtures;
use super::test_ports::{env_ports, key, key_map, live_vendor, live_with, ports, try_live};
use super::vendor_support::{
    CHAT_DATA, CHAT_RESULT, FIRST_CHUNK, SECOND_CHUNK, STREAM_DATA, applied_guardrails,
    chunk_items, http_plain_failure, object, other_failure, raised_failure, run_pre, run_stream,
    value, vendor_name,
};

const DYNAMO_NONE: &str = r#"{"finalAction":"NONE"}"#;
const DYNAMO_BLOCK: &str = r#"{"finalAction":"BLOCK","appliedPolicies":[{"policy":{"id":"1","name":"p"},"action":"BLOCK","outputs":{"message":"bad"}}]}"#;
const DYNAMO_MESSAGE: &str = "the DynamoAI guardrail blocked the request: 1 violation(s) detected\n\n- P:\n  Action: BLOCK\n  Message: bad\n  Policy ID: 1";
const ASSISTANT_HELLO: &str = r#"[{"role":"assistant","content":"hello"}]"#;
const ASSISTANT_THERE: &str = r#"[{"role":"assistant","content":"there"}]"#;

fn dynamoai_params(base: &str) -> String {
    format!(
        r#"{{"guardrail":"dynamoai","mode":["pre_call","during_call","post_call"],"default_on":true,"api_key":"dynamo-key","api_base":"{base}"}}"#
    )
}

#[tokio::test]
async fn prompt_dynamoai_builds_with_class_and_overrides() {
    let fixture = fixtures::serve_dynamoai(200, DYNAMO_NONE).await;
    let (live, _) = live_vendor("dynamo-build", &dynamoai_params(&fixture.base)).await;
    assert_eq!(vendor_name(&live), "DynamoAIGuardrails");
    assert_eq!(live.overrides(), overrides(PRE | MOD | POST | STREAM));
    assert!(!live.overrides().apply_guardrail);
}

#[tokio::test]
async fn prompt_dynamoai_pre_call_allows_and_records_header() {
    let fixture = fixtures::serve_dynamoai(200, DYNAMO_NONE).await;
    let (live, _) = live_vendor("dynamo-pre-allow", &dynamoai_params(&fixture.base)).await;
    let mut data = object(CHAT_DATA);
    let returned = run_pre(&live, &key("{}"), &mut data, "completion")
        .await
        .unwrap();
    assert!(returned.contains_key("messages"));
    let requests = fixture.recorded();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/v1/moderation/analyze/");
    assert_eq!(
        requests[0].authorization.as_deref(),
        Some("Bearer dynamo-key")
    );
    assert_eq!(requests[0].header("content-type"), Some("application/json"));
    assert_eq!(
        object(&requests[0].body),
        object(r#"{"messages":[{"role":"user","content":"hello"}]}"#)
    );
    assert_eq!(
        applied_guardrails(&returned),
        vec!["guard-dynamo-pre-allow".to_owned()]
    );
}

#[tokio::test]
async fn prompt_dynamoai_pre_call_blocks_with_error_message() {
    let fixture = fixtures::serve_dynamoai(200, DYNAMO_BLOCK).await;
    let (live, _) = live_vendor("dynamo-pre-block", &dynamoai_params(&fixture.base)).await;
    let mut data = object(CHAT_DATA);
    let raised = raised_failure(run_pre(&live, &key("{}"), &mut data, "completion").await);
    assert_eq!(
        raised.guardrail_name.as_deref(),
        Some("guard-dynamo-pre-block")
    );
    assert_eq!(raised.status_code, 400);
    assert!(raised.blocked_content);
    assert!(!raised.wrap_default_message);
    assert_eq!(raised.message, DYNAMO_MESSAGE);
    assert_eq!(fixture.requests(), 1);
}

#[tokio::test]
async fn prompt_dynamoai_moderation_allows_and_blocks() {
    let allow = fixtures::serve_dynamoai(200, DYNAMO_NONE).await;
    let (live, _) = live_vendor("dynamo-mod-allow", &dynamoai_params(&allow.base)).await;
    let mut data = object(CHAT_DATA);
    live.moderation(None, &mut data, "completion")
        .await
        .unwrap();
    let requests = allow.recorded();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/v1/moderation/analyze/");
    assert_eq!(
        applied_guardrails(&data),
        vec!["guard-dynamo-mod-allow".to_owned()]
    );
    let block = fixtures::serve_dynamoai(200, DYNAMO_BLOCK).await;
    let (blocked, _) = live_vendor("dynamo-mod-block", &dynamoai_params(&block.base)).await;
    let mut blocked_data = object(CHAT_DATA);
    let raised = raised_failure(
        blocked
            .moderation(None, &mut blocked_data, "completion")
            .await,
    );
    assert_eq!(raised.status_code, 400);
    assert!(raised.blocked_content);
    assert_eq!(raised.message, DYNAMO_MESSAGE);
}

#[tokio::test]
async fn prompt_dynamoai_pre_call_handles_empty_and_invalid_messages() {
    let fixture = fixtures::serve_dynamoai(200, DYNAMO_NONE).await;
    let (live, _) = live_vendor("dynamo-pre-empty", &dynamoai_params(&fixture.base)).await;
    let mut empty = object(r#"{"model":"gpt"}"#);
    let returned = run_pre(&live, &key("{}"), &mut empty, "completion")
        .await
        .unwrap();
    assert_eq!(fixture.requests(), 0);
    assert_eq!(
        applied_guardrails(&returned),
        vec!["guard-dynamo-pre-empty".to_owned()]
    );
    let mut null = object(r#"{"model":"gpt","messages":null}"#);
    run_pre(&live, &key("{}"), &mut null, "completion")
        .await
        .unwrap();
    assert_eq!(fixture.requests(), 0);
    let mut invalid = object(r#"{"model":"gpt","messages":{"a":1}}"#);
    let message = other_failure(run_pre(&live, &key("{}"), &mut invalid, "completion").await);
    assert_eq!(message, "messages must be an array");
}

#[tokio::test]
async fn prompt_dynamoai_post_call_allows_and_blocks() {
    let allow = fixtures::serve_dynamoai(200, DYNAMO_NONE).await;
    let (live, _) = live_vendor("dynamo-post-allow", &dynamoai_params(&allow.base)).await;
    let mut data = object(CHAT_DATA);
    let mut response = value(CHAT_RESULT);
    let returned = live
        .post_call_success(Some(&key("{}")), &mut data, Some(&mut response))
        .await
        .unwrap();
    assert_eq!(returned, None);
    assert_eq!(
        object(&allow.recorded()[0].body).get("messages"),
        Some(&value(ASSISTANT_THERE))
    );
    assert_eq!(
        applied_guardrails(&data),
        vec!["guard-dynamo-post-allow".to_owned()]
    );
    let block = fixtures::serve_dynamoai(200, DYNAMO_BLOCK).await;
    let (blocked, _) = live_vendor("dynamo-post-block", &dynamoai_params(&block.base)).await;
    let mut blocked_data = object(CHAT_DATA);
    let mut blocked_response = value(CHAT_RESULT);
    let raised = raised_failure(
        blocked
            .post_call_success(
                Some(&key("{}")),
                &mut blocked_data,
                Some(&mut blocked_response),
            )
            .await,
    );
    assert_eq!(
        raised.guardrail_name.as_deref(),
        Some("guard-dynamo-post-block")
    );
    assert_eq!(raised.status_code, 400);
    assert_eq!(raised.message, DYNAMO_MESSAGE);
}

#[tokio::test]
async fn prompt_dynamoai_post_call_skips_empty_text_and_handles_other_objects() {
    let fixture = fixtures::serve_dynamoai(200, DYNAMO_BLOCK).await;
    let (live, _) = live_vendor("dynamo-post-empty", &dynamoai_params(&fixture.base)).await;
    let mut data = object(CHAT_DATA);
    let mut empty = value(
        r#"{"id":"c1","object":"chat.completion","choices":[{"message":{"role":"assistant","content":""}}]}"#,
    );
    let returned = live
        .post_call_success(Some(&key("{}")), &mut data, Some(&mut empty))
        .await
        .unwrap();
    assert_eq!(returned, None);
    assert_eq!(fixture.requests(), 0);
    assert!(applied_guardrails(&data).is_empty());
    let mut other_data = object(CHAT_DATA);
    let mut other = value(r#"{"id":"r1","object":"response","output":[]}"#);
    live.post_call_success(Some(&key("{}")), &mut other_data, Some(&mut other))
        .await
        .unwrap();
    assert_eq!(fixture.requests(), 0);
    assert_eq!(
        applied_guardrails(&other_data),
        vec!["guard-dynamo-post-empty".to_owned()]
    );
}

#[tokio::test]
async fn prompt_dynamoai_stream_inspects_assembled_output_and_forwards_chunks() {
    let fixture = fixtures::serve_dynamoai(200, DYNAMO_NONE).await;
    let (live, _) = live_vendor("dynamo-stream-allow", &dynamoai_params(&fixture.base)).await;
    let mut data = object(STREAM_DATA);
    let key = key_map("{}");
    let items = chunk_items();
    let expected = items.clone();
    let (outcome, collected) = run_stream(&live, &key, &mut data, items).await;
    outcome.unwrap();
    assert_eq!(collected, expected);
    assert_eq!(
        applied_guardrails(&data),
        vec!["guard-dynamo-stream-allow".to_owned()]
    );
    assert_eq!(
        object(&fixture.recorded()[0].body).get("messages"),
        Some(&value(ASSISTANT_HELLO))
    );
}

#[tokio::test]
async fn prompt_dynamoai_stream_reads_byte_chunks() {
    let fixture = fixtures::serve_dynamoai(200, DYNAMO_NONE).await;
    let (live, _) = live_vendor("dynamo-stream-bytes", &dynamoai_params(&fixture.base)).await;
    let mut data = object(STREAM_DATA);
    let key = key_map("{}");
    let items = vec![
        StreamItem::Bytes(FIRST_CHUNK.as_bytes().to_vec()),
        StreamItem::Bytes(SECOND_CHUNK.as_bytes().to_vec()),
    ];
    let expected = items.clone();
    let (outcome, collected) = run_stream(&live, &key, &mut data, items).await;
    outcome.unwrap();
    assert_eq!(collected, expected);
    assert_eq!(
        object(&fixture.recorded()[0].body).get("messages"),
        Some(&value(ASSISTANT_HELLO))
    );
}

#[tokio::test]
async fn prompt_dynamoai_stream_blocks_flagged_output() {
    let fixture = fixtures::serve_dynamoai(200, DYNAMO_BLOCK).await;
    let (live, _) = live_vendor("dynamo-stream-block", &dynamoai_params(&fixture.base)).await;
    let mut data = object(STREAM_DATA);
    let key = key_map("{}");
    let (outcome, collected) = run_stream(&live, &key, &mut data, chunk_items()).await;
    let raised = raised_failure(outcome);
    assert_eq!(
        raised.guardrail_name.as_deref(),
        Some("guard-dynamo-stream-block")
    );
    assert_eq!(raised.status_code, 400);
    assert!(raised.blocked_content);
    assert_eq!(raised.message, DYNAMO_MESSAGE);
    assert!(collected.is_empty());
}

#[tokio::test]
async fn prompt_dynamoai_stream_skips_empty_text_without_request() {
    let fixture = fixtures::serve_dynamoai(200, DYNAMO_BLOCK).await;
    let (live, _) = live_vendor("dynamo-stream-empty", &dynamoai_params(&fixture.base)).await;
    let mut data = object(STREAM_DATA);
    let key = key_map("{}");
    let items = vec![StreamItem::Json(value(FIRST_CHUNK))];
    let expected = items.clone();
    let (outcome, collected) = run_stream(&live, &key, &mut data, items).await;
    outcome.unwrap();
    assert_eq!(collected, expected);
    assert_eq!(fixture.requests(), 0);
    assert!(applied_guardrails(&data).is_empty());
}

#[tokio::test]
async fn prompt_dynamoai_stream_gate_off_forwards_without_inspecting() {
    let fixture = fixtures::serve_dynamoai(200, DYNAMO_BLOCK).await;
    let config = format!(
        r#"{{"guardrail":"dynamoai","mode":["post_call"],"default_on":false,"api_key":"dynamo-key","api_base":"{}"}}"#,
        fixture.base
    );
    let (live, _) = live_vendor("dynamo-stream-off", &config).await;
    let mut data = object(STREAM_DATA);
    let key = key_map("{}");
    let items = chunk_items();
    let expected = items.clone();
    let (outcome, collected) = run_stream(&live, &key, &mut data, items).await;
    outcome.unwrap();
    assert_eq!(collected, expected);
    assert_eq!(fixture.requests(), 0);
    assert!(applied_guardrails(&data).is_empty());
}

#[tokio::test]
async fn prompt_dynamoai_build_reads_environment_fallback() {
    let fixture = fixtures::serve_dynamoai(200, DYNAMO_NONE).await;
    let settings = env_ports(&[
        ("DYNAMOAI_API_KEY", "env-key"),
        ("DYNAMOAI_API_BASE", &fixture.base),
        ("DYNAMOAI_POLICY_IDS", "p1,p2"),
        ("DYNAMOAI_MODEL_ID", "m1"),
    ]);
    let (live, _) = live_with(
        settings,
        "dynamo-env",
        r#"{"guardrail":"dynamoai","mode":["pre_call"],"default_on":true,"api_key":"","api_base":""}"#,
    )
    .await;
    let mut data = object(CHAT_DATA);
    run_pre(&live, &key("{}"), &mut data, "completion")
        .await
        .unwrap();
    let requests = fixture.recorded();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].authorization.as_deref(), Some("Bearer env-key"));
    let body = object(&requests[0].body);
    assert_eq!(body.get("policyIds"), Some(&value(r#"["p1","p2"]"#)));
    assert_eq!(body.get("modelId"), Some(&value(r#""m1""#)));
}

#[tokio::test]
async fn prompt_dynamoai_build_omits_empty_environment_fields() {
    let fixture = fixtures::serve_dynamoai(200, DYNAMO_NONE).await;
    let settings = env_ports(&[
        ("DYNAMOAI_API_KEY", "env-key"),
        ("DYNAMOAI_API_BASE", &fixture.base),
        ("DYNAMOAI_POLICY_IDS", ""),
        ("DYNAMOAI_MODEL_ID", ""),
    ]);
    let (live, _) = live_with(
        settings,
        "dynamo-env-empty",
        r#"{"guardrail":"dynamoai","mode":["pre_call"],"default_on":true}"#,
    )
    .await;
    let mut data = object(CHAT_DATA);
    run_pre(&live, &key("{}"), &mut data, "completion")
        .await
        .unwrap();
    let body = object(&fixture.recorded()[0].body);
    assert!(!body.contains_key("policyIds"));
    assert!(!body.contains_key("modelId"));
}

#[tokio::test]
async fn prompt_dynamoai_build_maps_startup_errors() {
    let (missing, _) = try_live(
        ports(),
        "dynamo-missing",
        r#"{"guardrail":"dynamoai","mode":["pre_call"],"default_on":true}"#,
    )
    .await;
    let Err(error) = missing else {
        panic!("expected the missing key to fail the build");
    };
    assert!(matches!(
        &error,
        ClassBuildError::PromptVendor(PromptVendorError::MissingApiKey {
            vendor: "DynamoAI",
            variable: "DYNAMOAI_API_KEY"
        })
    ));
    assert!(error.skips_startup());
    let (bad, _) = try_live(
        ports(),
        "dynamo-timeout",
        r#"{"guardrail":"dynamoai","mode":["pre_call"],"default_on":true,"api_key":"k","api_base":"http://127.0.0.1:9","timeout":-1}"#,
    )
    .await;
    let Err(timeout_error) = bad else {
        panic!("expected the timeout to fail the build");
    };
    assert!(matches!(
        &timeout_error,
        ClassBuildError::PromptVendor(PromptVendorError::Timeout(..))
    ));
    assert!(timeout_error.skips_startup());
}

#[tokio::test]
async fn prompt_dynamoai_maps_upstream_errors_to_http() {
    let status_fixture = fixtures::serve_dynamoai(429, "{}").await;
    let (live, _) = live_vendor("dynamo-status", &dynamoai_params(&status_fixture.base)).await;
    let mut data = object(CHAT_DATA);
    let (status, detail) =
        http_plain_failure(run_pre(&live, &key("{}"), &mut data, "completion").await);
    assert_eq!(status, 429);
    assert!(detail.contains("429"));
    let bad_fixture = fixtures::serve_dynamoai(200, "not json").await;
    let (broken, _) = live_vendor("dynamo-bad-json", &dynamoai_params(&bad_fixture.base)).await;
    let mut broken_data = object(CHAT_DATA);
    let (bad_status, bad_detail) =
        http_plain_failure(run_pre(&broken, &key("{}"), &mut broken_data, "completion").await);
    assert_eq!(bad_status, 500);
    assert!(bad_detail.contains("not valid JSON"));
}
