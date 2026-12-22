use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_core::guardrails::streaming_rewrite::traits::UserApiKey;
use betterlite_guardrails::guardrail_message_scope::StreamItem;

use super::fixtures;
use super::test_ports::{key, live_vendor};
use super::vendor_support::{
    CHAT_DATA, CHAT_RESULT, STREAM_DATA, applied_guardrails, chunk_items, detail_text,
    http_failure, object, other_failure, run_pre, run_stream, value,
};

const IBM_ALLOW: &str = "[[]]";
const IBM_BLOCK: &str = r#"[[{"detection_type":"jailbreak","score":0.9,"text":"bad"}]]"#;

fn ibm_params(base: &str, extra: &str) -> String {
    format!(
        r#"{{"guardrail":"ibm_guardrails","mode":["pre_call","during_call","post_call"],"default_on":true,"auth_token":"ibm-token","base_url":"{base}","detector_id":"det-1"{extra}}}"#
    )
}

fn contents(body: &str) -> Vec<GuardrailValue> {
    let fields = object(body);
    let Some(GuardrailValue::Array(items)) = fields.get("contents") else {
        panic!("IBM request body has no contents array");
    };
    items.clone()
}

#[tokio::test]
async fn detect_ibm_pre_call_allows_and_records_applied_guardrail() {
    let fixture = fixtures::serve_ibm(200, IBM_ALLOW).await;
    let (live, _) = live_vendor("ibm-pre-allow", &ibm_params(&fixture.base, "")).await;
    let mut data = object(CHAT_DATA);
    let returned = run_pre(&live, &key("{}"), &mut data, "completion")
        .await
        .unwrap();
    assert_eq!(applied_guardrails(&returned), vec!["guard-ibm-pre-allow"]);
    let requests = fixture.recorded();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/api/v1/text/contents");
    assert_eq!(
        requests[0].authorization.as_deref(),
        Some("Bearer ibm-token")
    );
    assert_eq!(requests[0].header("detector-id"), Some("det-1"));
    assert_eq!(contents(&requests[0].body), vec![value(r#""hello""#)]);
}

#[tokio::test]
async fn detect_ibm_pre_call_blocks_flagged_prompt() {
    let fixture = fixtures::serve_ibm(200, IBM_BLOCK).await;
    let (live, _) = live_vendor("ibm-pre-block", &ibm_params(&fixture.base, "")).await;
    let mut data = object(CHAT_DATA);
    let message = other_failure(run_pre(&live, &key("{}"), &mut data, "completion").await);
    assert!(message.starts_with("IBM Guardrail Detector failed: 1 violation(s) detected"));
    assert!(message.contains("JAILBREAK"));
    assert_eq!(fixture.requests(), 1);
}

#[tokio::test]
async fn detect_ibm_moderation_allows_and_blocks() {
    let allow = fixtures::serve_ibm(200, IBM_ALLOW).await;
    let (live, _) = live_vendor("ibm-mod-allow", &ibm_params(&allow.base, "")).await;
    let mut data = object(CHAT_DATA);
    live.moderation(Some(&key("{}")), &mut data, "completion")
        .await
        .unwrap();
    assert_eq!(applied_guardrails(&data), vec!["guard-ibm-mod-allow"]);
    assert_eq!(allow.requests(), 1);

    let block = fixtures::serve_ibm(200, IBM_BLOCK).await;
    let (block_live, _) = live_vendor("ibm-mod-block", &ibm_params(&block.base, "")).await;
    let mut block_data = object(CHAT_DATA);
    let message = other_failure(
        block_live
            .moderation(Some(&key("{}")), &mut block_data, "completion")
            .await,
    );
    assert!(message.starts_with("IBM Guardrail Detector failed: 1 violation(s) detected"));
}

#[tokio::test]
async fn detect_ibm_post_call_allows_and_blocks_model_response() {
    let allow = fixtures::serve_ibm(200, IBM_ALLOW).await;
    let (live, _) = live_vendor("ibm-post-allow", &ibm_params(&allow.base, "")).await;
    let mut data = object(CHAT_DATA);
    let mut response = value(CHAT_RESULT);
    let before = response.clone();
    let returned = live
        .post_call_success(Some(&key("{}")), &mut data, Some(&mut response))
        .await
        .unwrap();
    assert_eq!(returned, None);
    assert_eq!(response, before);
    assert_eq!(applied_guardrails(&data), vec!["guard-ibm-post-allow"]);
    let requests = allow.recorded();
    assert_eq!(requests.len(), 1);
    assert_eq!(contents(&requests[0].body), vec![value(r#""there""#)]);

    let block = fixtures::serve_ibm(200, IBM_BLOCK).await;
    let (block_live, _) = live_vendor("ibm-post-block", &ibm_params(&block.base, "")).await;
    let mut block_data = object(CHAT_DATA);
    let mut block_response = value(CHAT_RESULT);
    let message = other_failure(
        block_live
            .post_call_success(Some(&key("{}")), &mut block_data, Some(&mut block_response))
            .await,
    );
    assert!(message.starts_with("IBM Guardrail Detector failed: 1 violation(s) detected"));
}

#[tokio::test]
async fn detect_ibm_maps_detector_http_errors_to_http_object() {
    let fixture = fixtures::serve_ibm(503, "{}").await;
    let (live, _) = live_vendor("ibm-http", &ibm_params(&fixture.base, "")).await;
    let mut data = object(CHAT_DATA);
    let (status, detail) = http_failure(run_pre(&live, &key("{}"), &mut data, "completion").await);
    assert_eq!(status, 503);
    assert!(detail_text(&detail, "error").is_some());
}

#[tokio::test]
async fn detect_ibm_gate_off_skips_request() {
    let fixture = fixtures::serve_ibm(200, IBM_BLOCK).await;
    let params = format!(
        r#"{{"guardrail":"ibm_guardrails","mode":["pre_call","during_call","post_call"],"default_on":false,"auth_token":"ibm-token","base_url":"{}","detector_id":"det-1"}}"#,
        fixture.base
    );
    let (live, _) = live_vendor("ibm-gated", &params).await;
    let mut data = object(CHAT_DATA);
    let returned = run_pre(&live, &key("{}"), &mut data, "completion")
        .await
        .unwrap();
    assert_eq!(returned, data);
    assert_eq!(fixture.requests(), 0);
}

#[tokio::test]
async fn detect_ibm_passes_optional_params_headers_and_threshold() {
    let fixture = fixtures::serve_ibm(
        200,
        r#"[[{"detection_type":"jailbreak","score":0.5,"text":"low"}]]"#,
    )
    .await;
    let extra = r#","optional_params":{"detector_params":{"threshold":0.9},"extra_headers":{"x-custom":"yes"},"score_threshold":0.95}"#;
    let (live, _) = live_vendor("ibm-options", &ibm_params(&fixture.base, extra)).await;
    let mut data = object(CHAT_DATA);
    let returned = run_pre(&live, &key("{}"), &mut data, "completion")
        .await
        .unwrap();
    assert_eq!(applied_guardrails(&returned), vec!["guard-ibm-options"]);
    let requests = fixture.recorded();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].header("x-custom"), Some("yes"));
    let body = object(&requests[0].body);
    let Some(GuardrailValue::Object(params)) = body.get("detector_params") else {
        panic!("IBM request body has no detector_params object");
    };
    assert_eq!(params.get("threshold"), Some(&value("0.9")));
}

#[tokio::test]
async fn detect_ibm_streaming_relays_every_chunk_without_a_request() {
    let fixture = fixtures::serve_ibm(200, IBM_BLOCK).await;
    let (live, _) = live_vendor("ibm-stream", &ibm_params(&fixture.base, "")).await;
    let stream_key = UserApiKey::new();
    let mut data = object(STREAM_DATA);
    let mut items = chunk_items();
    items.insert(0, StreamItem::Bytes(b"data: flagged\n\n".to_vec()));
    let (outcome, collected) = run_stream(&live, &stream_key, &mut data, items.clone()).await;
    outcome.unwrap();
    assert_eq!(collected, items);
    assert_eq!(fixture.requests(), 0);
}

#[tokio::test]
async fn detect_ibm_build_accepts_every_event_hook_name() {
    let fixture = fixtures::serve_ibm(200, IBM_ALLOW).await;
    let modes = r#"["pre_call","post_call","during_call","logging_only","pre_mcp_call","during_mcp_call","post_mcp_call","realtime_input_transcription"]"#;
    let params = format!(
        r#"{{"guardrail":"ibm_guardrails","mode":{modes},"default_on":true,"auth_token":"t","base_url":"{}","detector_id":"d"}}"#,
        fixture.base
    );
    let (live, _) = live_vendor("ibm-hook-names", &params).await;
    assert_eq!(super::vendor_name(&live), "IBMGuardrailDetector");
}

#[tokio::test]
async fn detect_ibm_merges_existing_metadata_applied_guardrails() {
    let fixture = fixtures::serve_ibm(200, IBM_ALLOW).await;
    let (live, _) = live_vendor("ibm-merge", &ibm_params(&fixture.base, "")).await;
    let mut data = object(
        r#"{"model":"gpt","messages":[{"role":"user","content":"hello"}],"metadata":{"applied_guardrails":["dup","dup","guard-ibm-merge"],"trace":"keep"}}"#,
    );
    let returned = run_pre(&live, &key("{}"), &mut data, "completion")
        .await
        .unwrap();
    assert_eq!(
        applied_guardrails(&returned),
        vec!["dup", "dup", "guard-ibm-merge"]
    );
    let Some(GuardrailValue::Object(metadata)) = returned.get("metadata") else {
        panic!("the IBM metadata bucket is not an object");
    };
    assert_eq!(metadata.get("trace"), Some(&value(r#""keep""#)));
}
