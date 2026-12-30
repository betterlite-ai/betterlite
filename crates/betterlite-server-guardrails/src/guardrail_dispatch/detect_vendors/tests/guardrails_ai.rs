use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_guardrails::guardrail_message_scope::Object;

use super::fixtures;
use super::test_ports::{env_ports, key, live_vendor, live_with};
use super::vendor_support::{
    CHAT_DATA, CHAT_RESULT, LOGGING_KWARGS, LOGGING_RESULT, applied_guardrails, detail_text,
    http_failure, http_plain_failure, last_user_content, object, run_pre, value,
};

const GAI_ALLOW: &str =
    r#"{"callId":"c1","rawLlmOutput":"hello","validatedOutput":"masked","validationPassed":true}"#;
const GAI_BLOCK: &str =
    r#"{"callId":"c1","rawLlmOutput":"hello","validatedOutput":null,"validationPassed":false}"#;

fn gai_params(base: &str, extra: &str) -> String {
    format!(
        r#"{{"guardrail":"guardrails_ai","mode":["pre_call","post_call","logging_only"],"default_on":true,"guard_name":"my-guard","api_base":"{base}"{extra}}}"#
    )
}

fn chat_data() -> Object {
    object(CHAT_DATA)
}

#[tokio::test]
async fn detect_guardrails_ai_pre_call_rewrites_last_user_message() {
    let fixture = fixtures::serve_guardrails_ai(200, GAI_ALLOW).await;
    let (live, _) = live_vendor("gai-pre-allow", &gai_params(&fixture.base, "")).await;
    let mut data = chat_data();
    data.insert(
        "guardrails".to_owned(),
        value(r#"[{"guard-gai-pre-allow":{"extra_body":{"tenant":"t1"}}}]"#),
    );
    let returned = run_pre(&live, &key("{}"), &mut data, "completion")
        .await
        .unwrap();
    assert_eq!(last_user_content(&returned).as_deref(), Some("masked"));
    let requests = fixture.recorded();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/guards/my-guard/validate");
    assert_eq!(requests[0].header("content-type"), Some("application/json"));
    let body = object(&requests[0].body);
    assert_eq!(body.get("llmOutput"), Some(&value(r#""hello""#)));
    assert_eq!(body.get("tenant"), Some(&value(r#""t1""#)));
}

#[tokio::test]
async fn detect_guardrails_ai_pre_call_falls_back_to_raw_output_and_original() {
    let raw = fixtures::serve_guardrails_ai(
        200,
        r#"{"callId":"c1","rawLlmOutput":"raw","validatedOutput":"","validationPassed":true}"#,
    )
    .await;
    let (live, _) = live_vendor("gai-pre-raw", &gai_params(&raw.base, "")).await;
    let mut data = chat_data();
    let returned = run_pre(&live, &key("{}"), &mut data, "completion")
        .await
        .unwrap();
    assert_eq!(last_user_content(&returned).as_deref(), Some("raw"));

    let empty = fixtures::serve_guardrails_ai(
        200,
        r#"{"callId":"c1","rawLlmOutput":"","validatedOutput":"","validationPassed":true}"#,
    )
    .await;
    let (empty_live, _) = live_vendor("gai-pre-empty", &gai_params(&empty.base, "")).await;
    let mut empty_data = chat_data();
    let empty_returned = run_pre(&empty_live, &key("{}"), &mut empty_data, "completion")
        .await
        .unwrap();
    assert_eq!(last_user_content(&empty_returned).as_deref(), Some("hello"));
}

#[tokio::test]
async fn detect_guardrails_ai_pre_call_inputs_format_rewrites_message() {
    let fixture = fixtures::serve_guardrails_ai(
        200,
        r#"{"modelname":"m","modelversion":"v","outputs":[{"name":"text","shape":[1],"data":["masked"],"datatype":"BYTES"}]}"#,
    )
    .await;
    let (live, _) = live_vendor(
        "gai-pre-inputs",
        &gai_params(
            &fixture.base,
            r#","guardrails_ai_api_input_format":"inputs""#,
        ),
    )
    .await;
    let mut data = chat_data();
    let returned = run_pre(&live, &key("{}"), &mut data, "completion")
        .await
        .unwrap();
    assert_eq!(last_user_content(&returned).as_deref(), Some("masked"));
    let body = object(&fixture.recorded()[0].body);
    let Some(GuardrailValue::Array(inputs)) = body.get("inputs") else {
        panic!("the Guardrails AI inputs request has no inputs array");
    };
    let Some(GuardrailValue::Object(input)) = inputs.first() else {
        panic!("the Guardrails AI inputs entry is not an object");
    };
    assert_eq!(input.get("name"), Some(&value(r#""text""#)));
    assert_eq!(input.get("datatype"), Some(&value(r#""BYTES""#)));
    assert_eq!(input.get("data"), Some(&value(r#"["hello"]"#)));
}

#[tokio::test]
async fn detect_guardrails_ai_pre_call_blocks_llm_output() {
    let block = fixtures::serve_guardrails_ai(200, GAI_BLOCK).await;
    let (live, _) = live_vendor("gai-pre-block", &gai_params(&block.base, "")).await;
    let mut data = chat_data();
    let (status, detail) = http_failure(run_pre(&live, &key("{}"), &mut data, "completion").await);
    assert_eq!(status, 400);
    assert_eq!(
        detail_text(&detail, "error"),
        Some("Violated guardrail policy")
    );
    let Some(GuardrailValue::Object(body)) = detail.get("guardrails_ai_response") else {
        panic!("the Guardrails AI block has no response object");
    };
    assert_eq!(body.get("validationPassed"), Some(&value("false")));
    assert_eq!(body.get("callId"), Some(&value(r#""c1""#)));
}

#[tokio::test]
async fn detect_guardrails_ai_pre_call_blocks_inputs_as_json_or_text() {
    let json_block = fixtures::serve_guardrails_ai(400, r#"{"error":"blocked"}"#).await;
    let (live, _) = live_vendor(
        "gai-pre-json-block",
        &gai_params(
            &json_block.base,
            r#","guardrails_ai_api_input_format":"inputs""#,
        ),
    )
    .await;
    let mut data = chat_data();
    let (status, detail) = http_failure(run_pre(&live, &key("{}"), &mut data, "completion").await);
    assert_eq!(status, 400);
    assert_eq!(
        detail.get("guardrails_ai_response"),
        Some(&value(r#"{"error":"blocked"}"#))
    );

    let text_block = fixtures::serve_guardrails_ai(400, "plain text").await;
    let (text_live, _) = live_vendor(
        "gai-pre-text-block",
        &gai_params(
            &text_block.base,
            r#","guardrails_ai_api_input_format":"inputs""#,
        ),
    )
    .await;
    let mut text_data = chat_data();
    let (text_status, text_detail) =
        http_failure(run_pre(&text_live, &key("{}"), &mut text_data, "completion").await);
    assert_eq!(text_status, 400);
    assert_eq!(
        text_detail.get("guardrails_ai_response"),
        Some(&value(r#""plain text""#))
    );
}

#[tokio::test]
async fn detect_guardrails_ai_pre_call_maps_missing_output_and_upstream_status() {
    let missing = fixtures::serve_guardrails_ai(200, r#"{"outputs":[]}"#).await;
    let (live, _) = live_vendor(
        "gai-pre-missing",
        &gai_params(
            &missing.base,
            r#","guardrails_ai_api_input_format":"inputs""#,
        ),
    )
    .await;
    let mut data = chat_data();
    let (status, detail) =
        http_plain_failure(run_pre(&live, &key("{}"), &mut data, "completion").await);
    assert_eq!(status, 500);
    assert!(detail.contains("no output data"));

    let upstream = fixtures::serve_guardrails_ai(502, "{}").await;
    let (upstream_live, _) = live_vendor("gai-pre-upstream", &gai_params(&upstream.base, "")).await;
    let mut upstream_data = chat_data();
    let (upstream_status, upstream_detail) = http_plain_failure(
        run_pre(&upstream_live, &key("{}"), &mut upstream_data, "completion").await,
    );
    assert_eq!(upstream_status, 502);
    assert!(upstream_detail.contains("502"));
}

#[tokio::test]
async fn detect_guardrails_ai_pre_call_ignores_non_completion_and_missing_messages() {
    let fixture = fixtures::serve_guardrails_ai(200, GAI_BLOCK).await;
    let (live, _) = live_vendor("gai-pre-skip", &gai_params(&fixture.base, "")).await;
    let mut data = chat_data();
    let returned = run_pre(&live, &key("{}"), &mut data, "text_completion")
        .await
        .unwrap();
    assert_eq!(last_user_content(&returned).as_deref(), Some("hello"));

    let mut no_messages_data = object(r#"{"model":"gpt"}"#);
    let no_messages_returned = run_pre(&live, &key("{}"), &mut no_messages_data, "completion")
        .await
        .unwrap();
    assert!(!no_messages_returned.contains_key("messages"));

    let mut assistant_data =
        object(r#"{"model":"gpt","messages":[{"role":"assistant","content":"hi"}]}"#);
    let assistant_returned = run_pre(&live, &key("{}"), &mut assistant_data, "completion")
        .await
        .unwrap();
    assert_eq!(last_user_content(&assistant_returned), None);
    assert_eq!(fixture.requests(), 0);
}

#[tokio::test]
async fn detect_guardrails_ai_post_call_records_applied_and_blocks_violation() {
    let allow = fixtures::serve_guardrails_ai(200, GAI_ALLOW).await;
    let (live, _) = live_vendor("gai-post-allow", &gai_params(&allow.base, "")).await;
    let mut data = chat_data();
    data.insert(
        "guardrails".to_owned(),
        value(r#"[{"guard-gai-post-allow":{"extra_body":{"tenant":"t1"}}}]"#),
    );
    let mut response = value(CHAT_RESULT);
    let before = response.clone();
    let returned = live
        .post_call_success(Some(&key("{}")), &mut data, Some(&mut response))
        .await
        .unwrap();
    assert_eq!(returned, None);
    assert_eq!(response, before);
    assert_eq!(applied_guardrails(&data), vec!["guard-gai-post-allow"]);
    let body = object(&allow.recorded()[0].body);
    assert_eq!(body.get("llmOutput"), Some(&value(r#""there""#)));
    assert_eq!(body.get("tenant"), Some(&value(r#""t1""#)));

    let block = fixtures::serve_guardrails_ai(200, GAI_BLOCK).await;
    let (block_live, _) = live_vendor("gai-post-block", &gai_params(&block.base, "")).await;
    let mut block_data = chat_data();
    let mut block_response = value(CHAT_RESULT);
    let (status, detail) = http_failure(
        block_live
            .post_call_success(Some(&key("{}")), &mut block_data, Some(&mut block_response))
            .await,
    );
    assert_eq!(status, 400);
    assert_eq!(
        detail_text(&detail, "error"),
        Some("Violated guardrail policy")
    );
    assert_eq!(block.requests(), 1);
}

#[tokio::test]
async fn detect_guardrails_ai_post_call_skips_gate_non_chat_and_empty_content() {
    let fixture = fixtures::serve_guardrails_ai(200, GAI_BLOCK).await;
    let gated = format!(
        r#"{{"guardrail":"guardrails_ai","mode":["post_call"],"default_on":false,"guard_name":"my-guard","api_base":"{}"}}"#,
        fixture.base
    );
    let (live, _) = live_vendor("gai-post-gated", &gated).await;
    let mut data = chat_data();
    let mut response = value(CHAT_RESULT);
    let returned = live
        .post_call_success(Some(&key("{}")), &mut data, Some(&mut response))
        .await
        .unwrap();
    assert_eq!(returned, None);

    let (skip_live, _) = live_vendor("gai-post-skip", &gai_params(&fixture.base, "")).await;
    let mut skip_data = chat_data();
    let mut skip_response = value(r#"{"id":"t1","object":"text_completion","choices":[]}"#);
    let skip_returned = skip_live
        .post_call_success(Some(&key("{}")), &mut skip_data, Some(&mut skip_response))
        .await
        .unwrap();
    assert_eq!(skip_returned, None);

    let mut empty_data = chat_data();
    let mut empty_response = value(
        r#"{"id":"c1","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":""}}]}"#,
    );
    let empty_returned = live
        .post_call_success(Some(&key("{}")), &mut empty_data, Some(&mut empty_response))
        .await
        .unwrap();
    assert_eq!(empty_returned, None);
    assert_eq!(fixture.requests(), 0);
}

#[tokio::test]
async fn detect_guardrails_ai_logging_hook_rewrites_only_completion_calls() {
    let fixture = fixtures::serve_guardrails_ai(200, GAI_ALLOW).await;
    let (live, _) = live_vendor("gai-log", &gai_params(&fixture.base, "")).await;
    let mut kwargs = object(LOGGING_KWARGS);
    kwargs.insert(
        "guardrails".to_owned(),
        value(r#"[{"guard-gai-log":{"extra_body":{"tenant":"t1"}}}]"#),
    );
    let mut result = value(LOGGING_RESULT);
    let result_before = result.clone();
    live.logging_hook(&mut kwargs, &mut result, "completion")
        .await
        .unwrap();
    assert_eq!(last_user_content(&kwargs).as_deref(), Some("masked"));
    assert_eq!(result, result_before);
    let body = object(&fixture.recorded()[0].body);
    assert_eq!(body.get("llmOutput"), Some(&value(r#""hello""#)));
    assert_eq!(body.get("tenant"), Some(&value(r#""t1""#)));

    let mut other_kwargs = object(LOGGING_KWARGS);
    let other_before = other_kwargs.clone();
    let mut other_result = value(LOGGING_RESULT);
    let other_result_before = other_result.clone();
    live.logging_hook(&mut other_kwargs, &mut other_result, "text_completion")
        .await
        .unwrap();
    assert_eq!(other_kwargs, other_before);
    assert_eq!(other_result, other_result_before);

    let mut missing = object(r#"{"model":"gpt"}"#);
    let missing_before = missing.clone();
    live.logging_hook(&mut missing, &mut other_result, "completion")
        .await
        .unwrap();
    assert_eq!(missing, missing_before);
    assert_eq!(fixture.requests(), 1);
}

#[tokio::test]
async fn detect_guardrails_ai_logging_hook_propagates_block() {
    let fixture = fixtures::serve_guardrails_ai(200, GAI_BLOCK).await;
    let (live, _) = live_vendor("gai-log-block", &gai_params(&fixture.base, "")).await;
    let mut kwargs = object(LOGGING_KWARGS);
    let before = kwargs.clone();
    let mut result = value(LOGGING_RESULT);
    let (status, detail) = http_failure(
        live.logging_hook(&mut kwargs, &mut result, "completion")
            .await,
    );
    assert_eq!(status, 400);
    assert_eq!(
        detail_text(&detail, "error"),
        Some("Violated guardrail policy")
    );
    assert_eq!(kwargs, before);
    assert_eq!(fixture.requests(), 1);
}

#[tokio::test]
async fn detect_guardrails_ai_reads_api_base_from_environment() {
    let fixture = fixtures::serve_guardrails_ai(200, GAI_ALLOW).await;
    let settings = env_ports(&[("GUARDRAILS_AI_API_BASE", &fixture.base)]);
    let (live, _) = live_with(
        settings,
        "gai-env",
        r#"{"guardrail":"guardrails_ai","mode":["pre_call"],"default_on":true,"guard_name":"my-guard"}"#,
    )
    .await;
    let mut data = chat_data();
    let returned = run_pre(&live, &key("{}"), &mut data, "completion")
        .await
        .unwrap();
    assert_eq!(last_user_content(&returned).as_deref(), Some("masked"));
    assert_eq!(fixture.requests(), 1);
}
