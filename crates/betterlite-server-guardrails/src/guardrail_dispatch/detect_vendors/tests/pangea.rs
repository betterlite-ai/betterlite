use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_guardrails::guardrail_message_scope::Object;

use super::fixtures;
use super::test_ports::{key, live_vendor};
use super::vendor_support::{
    CHAT_RESULT, applied_guardrails, detail_text, http_failure, last_user_content, object,
    response_content, run_pre, value,
};

const PANGEA_ALLOW: &str = r#"{"result":{"blocked":false,"transformed":false}}"#;
const PANGEA_BLOCK: &str = r#"{"result":{"blocked":true}}"#;

fn pangea_params(base: &str) -> String {
    format!(
        r#"{{"guardrail":"pangea","mode":["pre_call","post_call"],"default_on":true,"api_key":"pangea-key","api_base":"{base}","pangea_input_recipe":"in-rec","pangea_output_recipe":"out-rec"}}"#
    )
}

fn chat_data() -> Object {
    object(
        r#"{"model":"gpt","messages":[{"role":"user","content":"hello"}],"litellm_metadata":{}}"#,
    )
}

#[tokio::test]
async fn detect_pangea_pre_call_allows_and_sends_request_without_key_fields() {
    let fixture = fixtures::serve_pangea(200, PANGEA_ALLOW).await;
    let (live, _) = live_vendor("pangea-pre-allow", &pangea_params(&fixture.base)).await;
    let mut data = chat_data();
    let caller =
        key(r#"{"user_id":"user-1","user_email":"user@example.com","key_alias":"alias-1"}"#);
    let returned = run_pre(&live, &caller, &mut data, "completion")
        .await
        .unwrap();
    assert_eq!(
        applied_guardrails(&returned),
        vec!["guard-pangea-pre-allow"]
    );
    let requests = fixture.recorded();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/v1beta/guard");
    assert_eq!(
        requests[0].authorization.as_deref(),
        Some("Bearer pangea-key")
    );
    let body = object(&requests[0].body);
    assert_eq!(body.get("debug"), Some(&value("false")));
    assert_eq!(body.get("event_type"), Some(&value(r#""input""#)));
    assert_eq!(body.get("recipe"), Some(&value(r#""in-rec""#)));
    let Some(GuardrailValue::Object(input)) = body.get("input") else {
        panic!("Pangea request has no input object");
    };
    assert!(input.contains_key("messages"));
    assert!(!input.contains_key("choices"));
    assert!(!requests[0].body.contains("user@example.com"));
    assert!(!requests[0].body.contains("user-1"));
    assert!(!requests[0].body.contains("alias-1"));
}

#[tokio::test]
async fn detect_pangea_pre_call_transforms_chat_messages() {
    let fixture = fixtures::serve_pangea(
        200,
        r#"{"result":{"blocked":false,"transformed":true,"output":{"messages":[{"role":"user","content":"masked"}]}}}"#,
    )
    .await;
    let (live, _) = live_vendor("pangea-pre-transform", &pangea_params(&fixture.base)).await;
    let mut data = chat_data();
    let returned = run_pre(&live, &key("{}"), &mut data, "completion")
        .await
        .unwrap();
    assert_eq!(last_user_content(&returned).as_deref(), Some("masked"));
}

#[tokio::test]
async fn detect_pangea_pre_call_transforms_text_completion_prompt() {
    let fixture = fixtures::serve_pangea(
        200,
        r#"{"result":{"blocked":false,"transformed":true,"output":{"messages":[{"role":"user","content":"masked"}]}}}"#,
    )
    .await;
    let (live, _) = live_vendor("pangea-pre-text", &pangea_params(&fixture.base)).await;
    let mut data = object(r#"{"model":"gpt","prompt":"hello"}"#);
    let returned = run_pre(&live, &key("{}"), &mut data, "text_completion")
        .await
        .unwrap();
    assert_eq!(returned.get("prompt"), Some(&value(r#""masked""#)));
    let request = object(&fixture.recorded()[0].body);
    let Some(GuardrailValue::Object(input)) = request.get("input") else {
        panic!("Pangea request has no input object");
    };
    assert!(input.contains_key("messages"));
    assert!(fixture.recorded()[0].body.contains(r#""hello""#));
}

#[tokio::test]
async fn detect_pangea_pre_call_blocks_flagged_prompt() {
    let fixture = fixtures::serve_pangea(200, PANGEA_BLOCK).await;
    let (live, _) = live_vendor("pangea-pre-block", &pangea_params(&fixture.base)).await;
    let mut data = chat_data();
    let (status, detail) = http_failure(run_pre(&live, &key("{}"), &mut data, "completion").await);
    assert_eq!(status, 400);
    assert_eq!(
        detail_text(&detail, "error"),
        Some("Violated Pangea guardrail policy")
    );
    assert_eq!(
        detail_text(&detail, "guardrail_name"),
        Some("guard-pangea-pre-block")
    );
    assert!(detail.get("exceptions").is_none());
}

#[tokio::test]
async fn detect_pangea_pre_call_maps_backend_and_missing_prompt_errors() {
    let failing = fixtures::serve_pangea(500, "{}").await;
    let (live, _) = live_vendor("pangea-pre-error", &pangea_params(&failing.base)).await;
    let mut data = chat_data();
    let (status, detail) = http_failure(run_pre(&live, &key("{}"), &mut data, "completion").await);
    assert_eq!(status, 500);
    assert_eq!(
        detail_text(&detail, "error"),
        Some("Error in Pangea Guardrail")
    );
    assert_eq!(
        detail_text(&detail, "guardrail_name"),
        Some("guard-pangea-pre-error")
    );
    assert!(detail_text(&detail, "exceptions").is_some());

    let idle = fixtures::serve_pangea(200, PANGEA_ALLOW).await;
    let (idle_live, _) = live_vendor("pangea-missing-prompt", &pangea_params(&idle.base)).await;
    let mut idle_data = object(r#"{"model":"gpt"}"#);
    let (idle_status, idle_detail) =
        http_failure(run_pre(&idle_live, &key("{}"), &mut idle_data, "text_completion").await);
    assert_eq!(idle_status, 500);
    assert!(detail_text(&idle_detail, "exceptions").is_some());
    assert_eq!(idle.requests(), 0);
}

#[tokio::test]
async fn detect_pangea_gate_off_skips_pre_and_post_requests() {
    let fixture = fixtures::serve_pangea(200, PANGEA_BLOCK).await;
    let params = format!(
        r#"{{"guardrail":"pangea","mode":["pre_call","post_call"],"default_on":false,"api_key":"pangea-key","api_base":"{}"}}"#,
        fixture.base
    );
    let (live, _) = live_vendor("pangea-gated", &params).await;
    let mut data = chat_data();
    let returned = run_pre(&live, &key("{}"), &mut data, "completion")
        .await
        .unwrap();
    assert_eq!(returned, data);
    let mut response = value(CHAT_RESULT);
    let post = live
        .post_call_success(Some(&key("{}")), &mut data, Some(&mut response))
        .await
        .unwrap();
    assert_eq!(post, None);
    assert_eq!(fixture.requests(), 0);
}

#[tokio::test]
async fn detect_pangea_post_call_allows_and_records_applied_in_litellm_metadata() {
    let fixture = fixtures::serve_pangea(200, PANGEA_ALLOW).await;
    let (live, _) = live_vendor("pangea-post-allow", &pangea_params(&fixture.base)).await;
    let mut data = chat_data();
    let mut response = value(CHAT_RESULT);
    let returned = live
        .post_call_success(Some(&key("{}")), &mut data, Some(&mut response))
        .await
        .unwrap();
    assert_eq!(returned, None);
    let Some(GuardrailValue::Object(metadata)) = data.get("litellm_metadata") else {
        panic!("the applied guardrail was not recorded in litellm_metadata");
    };
    assert_eq!(
        metadata.get("applied_guardrails"),
        Some(&value(r#"["guard-pangea-post-allow"]"#))
    );
    let requests = fixture.recorded();
    assert_eq!(requests.len(), 1);
    let body = object(&requests[0].body);
    assert_eq!(body.get("event_type"), Some(&value(r#""output""#)));
    assert_eq!(body.get("recipe"), Some(&value(r#""out-rec""#)));
    let Some(GuardrailValue::Object(input)) = body.get("input") else {
        panic!("Pangea request has no input object");
    };
    let Some(GuardrailValue::Array(choices)) = input.get("choices") else {
        panic!("Pangea request has no choices array");
    };
    assert_eq!(choices.len(), 1);
    assert!(requests[0].body.contains("\"there\""));
}

#[tokio::test]
async fn detect_pangea_post_call_transforms_chat_and_text_completion_choices() {
    let fixture = fixtures::serve_pangea(
        200,
        r#"{"result":{"blocked":false,"transformed":true,"output":{"choices":[{"index":0,"message":{"role":"assistant","content":"masked"}}]}}}"#,
    )
    .await;
    let (live, _) = live_vendor("pangea-post-transform", &pangea_params(&fixture.base)).await;
    let mut data = chat_data();
    let mut response = value(CHAT_RESULT);
    let returned = live
        .post_call_success(Some(&key("{}")), &mut data, Some(&mut response))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response_content(&returned).as_deref(), Some("masked"));
    assert_eq!(response_content(&response).as_deref(), Some("masked"));

    let text_fixture = fixtures::serve_pangea(
        200,
        r#"{"result":{"blocked":false,"transformed":true,"output":{"choices":[{"text":"masked"}]}}}"#,
    )
    .await;
    let (text_live, _) = live_vendor("pangea-post-text", &pangea_params(&text_fixture.base)).await;
    let mut text_data = object(r#"{"model":"gpt","prompt":"hello"}"#);
    let mut text_response =
        value(r#"{"id":"t1","object":"text_completion","choices":[{"text":"there"}]}"#);
    let text_returned = text_live
        .post_call_success(Some(&key("{}")), &mut text_data, Some(&mut text_response))
        .await
        .unwrap()
        .unwrap();
    let GuardrailValue::Object(fields) = &text_returned else {
        panic!("the Pangea post call returned a non-object");
    };
    assert_eq!(
        fields.get("choices"),
        Some(&value(r#"[{"text":"masked"}]"#))
    );
}

#[tokio::test]
async fn detect_pangea_post_call_blocks_and_reports_missing_choices() {
    let block = fixtures::serve_pangea(200, PANGEA_BLOCK).await;
    let (live, _) = live_vendor("pangea-post-block", &pangea_params(&block.base)).await;
    let mut data = chat_data();
    let mut response = value(CHAT_RESULT);
    let (status, detail) = http_failure(
        live.post_call_success(Some(&key("{}")), &mut data, Some(&mut response))
            .await,
    );
    assert_eq!(status, 400);
    assert_eq!(
        detail_text(&detail, "error"),
        Some("Violated Pangea guardrail policy")
    );

    let broken = fixtures::serve_pangea(
        200,
        r#"{"result":{"blocked":false,"transformed":true,"output":{}}}"#,
    )
    .await;
    let (broken_live, _) = live_vendor("pangea-post-broken", &pangea_params(&broken.base)).await;
    let mut broken_data = chat_data();
    let mut broken_response = value(CHAT_RESULT);
    let (broken_status, broken_detail) = http_failure(
        broken_live
            .post_call_success(
                Some(&key("{}")),
                &mut broken_data,
                Some(&mut broken_response),
            )
            .await,
    );
    assert_eq!(broken_status, 500);
    assert!(detail_text(&broken_detail, "exceptions").is_some());
}

#[tokio::test]
async fn detect_pangea_post_call_skips_without_messages_or_chat_object() {
    let fixture = fixtures::serve_pangea(200, PANGEA_BLOCK).await;
    let (live, _) = live_vendor("pangea-post-skip", &pangea_params(&fixture.base)).await;
    let mut data = object(r#"{"model":"gpt"}"#);
    let mut response = value(CHAT_RESULT);
    let returned = live
        .post_call_success(Some(&key("{}")), &mut data, Some(&mut response))
        .await
        .unwrap();
    assert_eq!(returned, None);

    let mut skip_data = chat_data();
    let mut skip_response = value(r#"{"id":"x","object":"response"}"#);
    let skip_returned = live
        .post_call_success(Some(&key("{}")), &mut skip_data, Some(&mut skip_response))
        .await
        .unwrap();
    assert_eq!(skip_returned, None);
    assert_eq!(fixture.requests(), 0);
}
