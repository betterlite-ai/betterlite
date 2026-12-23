use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::contract::GuardrailContract as _;
use betterlite_guardrails::guardrail_base::inputs::GuardrailApiInputs;
use betterlite_guardrails::guardrail_message_scope::StreamItem;
use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;
use betterlite_guardrails::guardrail_registry::classes::prompt_vendor_error::PromptVendorError;

use super::super::{MOD, POST, PRE, STREAM, overrides};
use super::fixtures;
use super::test_ports::{env_ports, key, key_map, live_vendor, live_with, ports, try_live};
use super::vendor_support::{
    CHAT_DATA, CHAT_RESULT, FIRST_CHUNK, SECOND_CHUNK, STREAM_DATA, applied_guardrails,
    chunk_items, object, other_failure, raised_failure, run_pre, run_stream, value, vendor_name,
};

const ENKRYPT_ALLOW: &str = r#"{"summary":{},"details":{}}"#;
const ENKRYPT_BLOCK: &str =
    r#"{"summary":{"prompt_injection":1},"details":{"prompt_injection":{"score":0.8}}}"#;
const ENKRYPT_MESSAGE: &str =
    "EnkryptAI guardrail detected 1 violation(s):\n- PROMPT_INJECTION: details: {\"score\":0.8}";

fn enkryptai_params(base: &str) -> String {
    format!(
        r#"{{"guardrail":"enkryptai","mode":["pre_call","during_call","post_call"],"default_on":true,"api_key":"enkrypt-key","api_base":"{base}","policy_name":"policy-a"}}"#
    )
}

#[tokio::test]
async fn prompt_enkryptai_builds_with_class_and_overrides() {
    let fixture = fixtures::serve_enkryptai(200, ENKRYPT_ALLOW).await;
    let (live, _) = live_vendor("enkrypt-build", &enkryptai_params(&fixture.base)).await;
    assert_eq!(vendor_name(&live), "EnkryptAIGuardrails");
    let mut expected = overrides(PRE | MOD | POST | STREAM);
    expected.apply_guardrail = true;
    assert_eq!(live.overrides(), expected);
}

#[tokio::test]
async fn prompt_enkryptai_pre_call_allows_and_records_header() {
    let fixture = fixtures::serve_enkryptai(200, ENKRYPT_ALLOW).await;
    let (live, _) = live_vendor("enkrypt-pre-allow", &enkryptai_params(&fixture.base)).await;
    let mut data = object(CHAT_DATA);
    let returned = run_pre(&live, &key("{}"), &mut data, "completion")
        .await
        .unwrap();
    let requests = fixture.recorded();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/guardrails/policy/detect");
    assert_eq!(requests[0].header("apikey"), Some("enkrypt-key"));
    assert_eq!(requests[0].header("x-enkrypt-policy"), Some("policy-a"));
    assert_eq!(requests[0].header("content-type"), Some("application/json"));
    assert_eq!(object(&requests[0].body), object(r#"{"text":"hello"}"#));
    assert_eq!(
        applied_guardrails(&returned),
        vec!["guard-enkrypt-pre-allow".to_owned()]
    );
}

#[tokio::test]
async fn prompt_enkryptai_pre_call_blocks_with_detection_message() {
    let fixture = fixtures::serve_enkryptai(200, ENKRYPT_BLOCK).await;
    let (live, _) = live_vendor("enkrypt-pre-block", &enkryptai_params(&fixture.base)).await;
    let mut data = object(CHAT_DATA);
    let raised = raised_failure(run_pre(&live, &key("{}"), &mut data, "completion").await);
    assert_eq!(
        raised.guardrail_name.as_deref(),
        Some("guard-enkrypt-pre-block")
    );
    assert_eq!(raised.status_code, 400);
    assert!(raised.blocked_content);
    assert!(!raised.wrap_default_message);
    assert_eq!(raised.message, ENKRYPT_MESSAGE);
    assert_eq!(fixture.requests(), 1);
}

#[tokio::test]
async fn prompt_enkryptai_pre_call_inspects_text_messages_and_records_empty_runs() {
    let fixture = fixtures::serve_enkryptai(200, ENKRYPT_ALLOW).await;
    let (live, _) = live_vendor("enkrypt-pre-messages", &enkryptai_params(&fixture.base)).await;
    let mut data = object(
        r#"{"model":"gpt","messages":[{"role":"user","content":"hello"},{"role":"user","content":7},{"role":"assistant","content":"second"}]}"#,
    );
    let returned = run_pre(&live, &key("{}"), &mut data, "completion")
        .await
        .unwrap();
    let requests = fixture.recorded();
    assert_eq!(requests.len(), 2);
    assert_eq!(object(&requests[0].body), object(r#"{"text":"hello"}"#));
    assert_eq!(object(&requests[1].body), object(r#"{"text":"second"}"#));
    assert_eq!(
        applied_guardrails(&returned),
        vec!["guard-enkrypt-pre-messages".to_owned()]
    );
    let mut empty = object(r#"{"model":"gpt"}"#);
    let empty_returned = run_pre(&live, &key("{}"), &mut empty, "completion")
        .await
        .unwrap();
    assert_eq!(fixture.requests(), 2);
    assert_eq!(
        applied_guardrails(&empty_returned),
        vec!["guard-enkrypt-pre-messages".to_owned()]
    );
}

#[tokio::test]
async fn prompt_enkryptai_moderation_allows_and_blocks() {
    let allow = fixtures::serve_enkryptai(200, ENKRYPT_ALLOW).await;
    let (live, _) = live_vendor("enkrypt-mod-allow", &enkryptai_params(&allow.base)).await;
    let mut data = object(CHAT_DATA);
    live.moderation(Some(&key("{}")), &mut data, "completion")
        .await
        .unwrap();
    assert_eq!(allow.requests(), 1);
    assert_eq!(
        object(&allow.recorded()[0].body),
        object(r#"{"text":"hello"}"#)
    );
    assert_eq!(
        applied_guardrails(&data),
        vec!["guard-enkrypt-mod-allow".to_owned()]
    );
    let block = fixtures::serve_enkryptai(200, ENKRYPT_BLOCK).await;
    let (blocked, _) = live_vendor("enkrypt-mod-block", &enkryptai_params(&block.base)).await;
    let mut blocked_data = object(CHAT_DATA);
    let raised = raised_failure(
        blocked
            .moderation(Some(&key("{}")), &mut blocked_data, "completion")
            .await,
    );
    assert_eq!(raised.status_code, 400);
    assert_eq!(raised.message, ENKRYPT_MESSAGE);
}

#[tokio::test]
async fn prompt_enkryptai_post_call_allows_choice_text() {
    let fixture = fixtures::serve_enkryptai(200, ENKRYPT_ALLOW).await;
    let (live, _) = live_vendor("enkrypt-post-allow", &enkryptai_params(&fixture.base)).await;
    let mut data = object(CHAT_DATA);
    let mut response = value(CHAT_RESULT);
    let returned = live
        .post_call_success(Some(&key("{}")), &mut data, Some(&mut response))
        .await
        .unwrap();
    assert_eq!(returned, None);
    assert_eq!(
        object(&fixture.recorded()[0].body),
        object(r#"{"text":"there"}"#)
    );
    assert_eq!(
        applied_guardrails(&data),
        vec!["guard-enkrypt-post-allow".to_owned()]
    );
}

#[tokio::test]
async fn prompt_enkryptai_post_call_blocks_choice_text() {
    let fixture = fixtures::serve_enkryptai(200, ENKRYPT_BLOCK).await;
    let (live, _) = live_vendor("enkrypt-post-block", &enkryptai_params(&fixture.base)).await;
    let mut data = object(CHAT_DATA);
    let mut response = value(CHAT_RESULT);
    let raised = raised_failure(
        live.post_call_success(Some(&key("{}")), &mut data, Some(&mut response))
            .await,
    );
    assert_eq!(
        raised.guardrail_name.as_deref(),
        Some("guard-enkrypt-post-block")
    );
    assert_eq!(raised.status_code, 400);
    assert!(raised.blocked_content);
    assert_eq!(raised.message, ENKRYPT_MESSAGE);
}

#[tokio::test]
async fn prompt_enkryptai_post_call_skips_empty_text_and_records_other_objects() {
    let fixture = fixtures::serve_enkryptai(200, ENKRYPT_BLOCK).await;
    let (live, _) = live_vendor("enkrypt-post-empty", &enkryptai_params(&fixture.base)).await;
    let mut data = object(CHAT_DATA);
    let mut empty = value(
        r#"{"id":"c1","object":"chat.completion","choices":[{"message":{"role":"assistant","content":""}}]}"#,
    );
    live.post_call_success(Some(&key("{}")), &mut data, Some(&mut empty))
        .await
        .unwrap();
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
        vec!["guard-enkrypt-post-empty".to_owned()]
    );
}

#[tokio::test]
async fn prompt_enkryptai_stream_inspects_assembled_output_and_forwards_chunks() {
    let fixture = fixtures::serve_enkryptai(200, ENKRYPT_ALLOW).await;
    let (live, _) = live_vendor("enkrypt-stream-allow", &enkryptai_params(&fixture.base)).await;
    let mut data = object(STREAM_DATA);
    let key = key_map("{}");
    let items = chunk_items();
    let expected = items.clone();
    let (outcome, collected) = run_stream(&live, &key, &mut data, items).await;
    outcome.unwrap();
    assert_eq!(collected, expected);
    assert_eq!(
        object(&fixture.recorded()[0].body),
        object(r#"{"text":"hello"}"#)
    );
    assert_eq!(
        applied_guardrails(&data),
        vec!["guard-enkrypt-stream-allow".to_owned()]
    );
}

#[tokio::test]
async fn prompt_enkryptai_stream_reads_byte_chunks() {
    let fixture = fixtures::serve_enkryptai(200, ENKRYPT_ALLOW).await;
    let (live, _) = live_vendor("enkrypt-stream-bytes", &enkryptai_params(&fixture.base)).await;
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
        object(&fixture.recorded()[0].body),
        object(r#"{"text":"hello"}"#)
    );
}

#[tokio::test]
async fn prompt_enkryptai_stream_blocks_flagged_output() {
    let fixture = fixtures::serve_enkryptai(200, ENKRYPT_BLOCK).await;
    let (live, _) = live_vendor("enkrypt-stream-block", &enkryptai_params(&fixture.base)).await;
    let mut data = object(STREAM_DATA);
    let key = key_map("{}");
    let (outcome, collected) = run_stream(&live, &key, &mut data, chunk_items()).await;
    let raised = raised_failure(outcome);
    assert_eq!(
        raised.guardrail_name.as_deref(),
        Some("guard-enkrypt-stream-block")
    );
    assert_eq!(raised.status_code, 400);
    assert!(raised.blocked_content);
    assert_eq!(raised.message, ENKRYPT_MESSAGE);
    assert!(collected.is_empty());
}

#[tokio::test]
async fn prompt_enkryptai_stream_skips_empty_text_without_request() {
    let fixture = fixtures::serve_enkryptai(200, ENKRYPT_BLOCK).await;
    let (live, _) = live_vendor("enkrypt-stream-empty", &enkryptai_params(&fixture.base)).await;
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
async fn prompt_enkryptai_stream_gate_off_forwards_without_inspecting() {
    let fixture = fixtures::serve_enkryptai(200, ENKRYPT_BLOCK).await;
    let config = format!(
        r#"{{"guardrail":"enkryptai","mode":["post_call"],"default_on":false,"api_key":"enkrypt-key","api_base":"{}"}}"#,
        fixture.base
    );
    let (live, _) = live_vendor("enkrypt-stream-off", &config).await;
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
async fn prompt_enkryptai_apply_guardrail_allows_and_blocks_texts() {
    let allow = fixtures::serve_enkryptai(200, ENKRYPT_ALLOW).await;
    let (live, _) = live_vendor("enkrypt-apply-allow", &enkryptai_params(&allow.base)).await;
    let inputs: GuardrailApiInputs = serde_json::from_str(r#"{"texts":["hello"]}"#).unwrap();
    let mut data = object("{}");
    let returned = live
        .apply_guardrail(inputs.clone(), &mut data, GuardrailInputType::Request, None)
        .await
        .unwrap();
    assert_eq!(returned, inputs);
    assert_eq!(allow.requests(), 1);
    let block = fixtures::serve_enkryptai(200, ENKRYPT_BLOCK).await;
    let (blocked, _) = live_vendor("enkrypt-apply-block", &enkryptai_params(&block.base)).await;
    let mut blocked_data = object("{}");
    let raised = raised_failure(
        blocked
            .apply_guardrail(inputs, &mut blocked_data, GuardrailInputType::Request, None)
            .await,
    );
    assert_eq!(raised.status_code, 400);
    assert_eq!(raised.message, ENKRYPT_MESSAGE);
}

#[tokio::test]
async fn prompt_enkryptai_maps_upstream_errors_to_other() {
    let fixture = fixtures::serve_enkryptai(503, "{}").await;
    let (live, _) = live_vendor("enkrypt-status", &enkryptai_params(&fixture.base)).await;
    let mut data = object(CHAT_DATA);
    let message = other_failure(run_pre(&live, &key("{}"), &mut data, "completion").await);
    assert!(message.contains("503"));
}

#[tokio::test]
async fn prompt_enkryptai_build_reads_environment_fallback() {
    let fixture = fixtures::serve_enkryptai(200, ENKRYPT_ALLOW).await;
    let settings = env_ports(&[
        ("ENKRYPTAI_API_KEY", "env-key"),
        ("ENKRYPTAI_API_BASE", &fixture.base),
    ]);
    let (live, _) = live_with(
        settings,
        "enkrypt-env",
        r#"{"guardrail":"enkryptai","mode":["pre_call"],"default_on":true}"#,
    )
    .await;
    let mut data = object(CHAT_DATA);
    let returned = run_pre(&live, &key("{}"), &mut data, "completion")
        .await
        .unwrap();
    let requests = fixture.recorded();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/guardrails/policy/detect");
    assert_eq!(requests[0].header("apikey"), Some("env-key"));
    assert_eq!(requests[0].header("x-enkrypt-policy"), None);
    assert_eq!(
        applied_guardrails(&returned),
        vec!["guard-enkrypt-env".to_owned()]
    );
}

#[tokio::test]
async fn prompt_enkryptai_build_maps_startup_errors() {
    let (missing, _) = try_live(
        ports(),
        "enkrypt-missing",
        r#"{"guardrail":"enkryptai","mode":["pre_call"],"default_on":true}"#,
    )
    .await;
    let Err(error) = missing else {
        panic!("expected the missing key to fail the build");
    };
    assert!(matches!(
        &error,
        ClassBuildError::PromptVendor(PromptVendorError::MissingApiKey {
            vendor: "EnkryptAI",
            variable: "ENKRYPTAI_API_KEY"
        })
    ));
    assert!(error.skips_startup());
    let (bad, _) = try_live(
        ports(),
        "enkrypt-timeout",
        r#"{"guardrail":"enkryptai","mode":["pre_call"],"default_on":true,"api_key":"k","api_base":"http://127.0.0.1:9","timeout":-1}"#,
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
