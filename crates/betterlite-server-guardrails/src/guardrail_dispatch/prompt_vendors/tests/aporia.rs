use betterlite_guardrails::aporia_guardrail::error::AporiaGuardrailError;
use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;
use betterlite_guardrails::guardrail_registry::classes::prompt_vendor_error::PromptVendorError;

use super::super::{MOD, POST, overrides};
use super::fixtures;
use super::test_ports::{env_ports, key, live_vendor, live_with, ports, try_live};
use super::vendor_support::{
    CHAT_DATA, CHAT_RESULT, applied_guardrails, detail_text, http_failure, http_plain_failure,
    object, other_failure, value, vendor_name,
};

const APORIA_ALLOW: &str = r#"{"action":"pass"}"#;
const APORIA_BLOCK: &str = r#"{"action":"block","validation":"unsafe"}"#;

fn aporia_params(base: &str) -> String {
    format!(
        r#"{{"guardrail":"aporia","mode":["during_call","post_call"],"default_on":true,"api_key":"aporia-key","api_base":"{base}"}}"#
    )
}

#[tokio::test]
async fn prompt_aporia_builds_with_class_and_overrides() {
    let fixture = fixtures::serve_aporia(200, APORIA_ALLOW).await;
    let (live, _) = live_vendor("aporia-build", &aporia_params(&fixture.base)).await;
    assert_eq!(vendor_name(&live), "AporiaGuardrail");
    assert_eq!(live.overrides(), overrides(MOD | POST));
    assert!(!live.overrides().apply_guardrail);
}

#[tokio::test]
async fn prompt_aporia_moderation_allows_transforms_roles_and_records_header() {
    let fixture = fixtures::serve_aporia(200, APORIA_ALLOW).await;
    let (live, _) = live_vendor("aporia-mod-allow", &aporia_params(&fixture.base)).await;
    let mut data = object(
        r#"{"model":"gpt","messages":[{"role":"user","content":"hello"},{"role":"tool","content":"out","tool_call_id":"call-1"}]}"#,
    );
    live.moderation(Some(&key("{}")), &mut data, "completion")
        .await
        .unwrap();
    let requests = fixture.recorded();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/validate");
    assert_eq!(requests[0].header("x-aporia-api-key"), Some("aporia-key"));
    assert_eq!(
        object(&requests[0].body),
        object(
            r#"{"messages":[{"role":"user","content":"hello"},{"role":"other","content":"out","tool_call_id":"call-1"}],"validation_target":"prompt"}"#
        )
    );
    assert_eq!(
        applied_guardrails(&data),
        vec!["guard-aporia-mod-allow".to_owned()]
    );
}

#[tokio::test]
async fn prompt_aporia_moderation_blocks_with_aporia_response_detail() {
    let fixture = fixtures::serve_aporia(200, APORIA_BLOCK).await;
    let (live, _) = live_vendor("aporia-mod-block", &aporia_params(&fixture.base)).await;
    let mut data = object(CHAT_DATA);
    let (status, detail) = http_failure(
        live.moderation(Some(&key("{}")), &mut data, "completion")
            .await,
    );
    assert_eq!(status, 400);
    assert_eq!(
        detail_text(&detail, "error"),
        Some("Violated guardrail policy")
    );
    assert_eq!(detail.get("aporia_ai_response"), Some(&value(APORIA_BLOCK)));
}

#[tokio::test]
async fn prompt_aporia_moderation_respects_metadata_guardrails_and_dynamic_params() {
    let fixture = fixtures::serve_aporia(200, APORIA_ALLOW).await;
    let (live, _) = live_vendor("aporia-meta", &aporia_params(&fixture.base)).await;
    let mut disabled = object(
        r#"{"model":"gpt","messages":[{"role":"user","content":"hello"}],"metadata":{"guardrails":{"guard-aporia-meta":false}}}"#,
    );
    live.moderation(Some(&key("{}")), &mut disabled, "completion")
        .await
        .unwrap();
    assert_eq!(fixture.requests(), 0);
    assert!(applied_guardrails(&disabled).is_empty());
    let mut enabled = object(
        r#"{"model":"gpt","messages":[{"role":"user","content":"hello"}],"metadata":{"guardrails":[{"guard-aporia-meta":{"extra_body":{"foo":"bar"}}}]}}"#,
    );
    live.moderation(Some(&key("{}")), &mut enabled, "completion")
        .await
        .unwrap();
    assert_eq!(fixture.requests(), 1);
    assert_eq!(
        object(&fixture.recorded()[0].body).get("foo"),
        Some(&value(r#""bar""#))
    );
    assert_eq!(
        applied_guardrails(&enabled),
        vec!["guard-aporia-meta".to_owned()]
    );
}

#[tokio::test]
async fn prompt_aporia_moderation_skips_missing_messages_and_rejects_bad_entries() {
    let fixture = fixtures::serve_aporia(200, APORIA_ALLOW).await;
    let (live, _) = live_vendor("aporia-no-messages", &aporia_params(&fixture.base)).await;
    let mut without = object(r#"{"model":"gpt"}"#);
    live.moderation(Some(&key("{}")), &mut without, "completion")
        .await
        .unwrap();
    assert_eq!(fixture.requests(), 0);
    assert!(applied_guardrails(&without).is_empty());
    let mut malformed = object(r#"{"model":"gpt","messages":["bad"]}"#);
    let message = other_failure(
        live.moderation(Some(&key("{}")), &mut malformed, "completion")
            .await,
    );
    assert_eq!(message, "messages entries must be objects");
    assert_eq!(fixture.requests(), 0);
}

#[tokio::test]
async fn prompt_aporia_moderation_maps_upstream_status_to_http() {
    let fixture = fixtures::serve_aporia(503, "{}").await;
    let (live, _) = live_vendor("aporia-status", &aporia_params(&fixture.base)).await;
    let mut data = object(CHAT_DATA);
    let (status, detail) = http_plain_failure(
        live.moderation(Some(&key("{}")), &mut data, "completion")
            .await,
    );
    assert_eq!(status, 503);
    assert!(detail.contains("503"));
}

#[tokio::test]
async fn prompt_aporia_post_call_allows_and_inspects_response() {
    let fixture = fixtures::serve_aporia(200, APORIA_ALLOW).await;
    let (live, _) = live_vendor("aporia-post-allow", &aporia_params(&fixture.base)).await;
    let mut data = object(CHAT_DATA);
    let mut response = value(CHAT_RESULT);
    let returned = live
        .post_call_success(Some(&key("{}")), &mut data, Some(&mut response))
        .await
        .unwrap();
    assert_eq!(returned, None);
    let requests = fixture.recorded();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        object(&requests[0].body),
        object(
            r#"{"messages":[{"role":"user","content":"hello"}],"response":"there","validation_target":"both"}"#
        )
    );
    assert_eq!(
        applied_guardrails(&data),
        vec!["guard-aporia-post-allow".to_owned()]
    );
}

#[tokio::test]
async fn prompt_aporia_post_call_blocks_with_aporia_response_detail() {
    let fixture = fixtures::serve_aporia(200, APORIA_BLOCK).await;
    let (live, _) = live_vendor("aporia-post-block", &aporia_params(&fixture.base)).await;
    let mut data = object(CHAT_DATA);
    let mut response = value(CHAT_RESULT);
    let (status, detail) = http_failure(
        live.post_call_success(Some(&key("{}")), &mut data, Some(&mut response))
            .await,
    );
    assert_eq!(status, 400);
    assert_eq!(
        detail_text(&detail, "error"),
        Some("Violated guardrail policy")
    );
    assert_eq!(detail.get("aporia_ai_response"), Some(&value(APORIA_BLOCK)));
}

#[tokio::test]
async fn prompt_aporia_post_call_leaves_other_response_objects_alone() {
    let fixture = fixtures::serve_aporia(200, APORIA_BLOCK).await;
    let (live, _) = live_vendor("aporia-post-other", &aporia_params(&fixture.base)).await;
    let mut data = object(CHAT_DATA);
    let mut response = value(r#"{"id":"r1","object":"text_completion"}"#);
    let returned = live
        .post_call_success(Some(&key("{}")), &mut data, Some(&mut response))
        .await
        .unwrap();
    assert_eq!(returned, None);
    assert_eq!(fixture.requests(), 0);
    assert!(applied_guardrails(&data).is_empty());
}

#[tokio::test]
async fn prompt_aporia_post_call_keeps_empty_and_concatenates_multiple_choices() {
    let fixture = fixtures::serve_aporia(200, APORIA_ALLOW).await;
    let (live, _) = live_vendor("aporia-post-text", &aporia_params(&fixture.base)).await;
    let mut data = object(CHAT_DATA);
    let mut empty = value(
        r#"{"id":"c1","object":"chat.completion","choices":[{"message":{"role":"assistant","content":""}}]}"#,
    );
    live.post_call_success(Some(&key("{}")), &mut data, Some(&mut empty))
        .await
        .unwrap();
    let body = object(&fixture.recorded()[0].body);
    assert_eq!(body.get("response"), Some(&value(r#""""#)));
    assert_eq!(body.get("validation_target"), Some(&value(r#""prompt""#)));
    let mut many_data = object(CHAT_DATA);
    let mut many = value(
        r#"{"id":"c1","object":"chat.completion","choices":[{"message":{"role":"assistant","content":"a"}},{"message":{"content":"b"}}]}"#,
    );
    live.post_call_success(Some(&key("{}")), &mut many_data, Some(&mut many))
        .await
        .unwrap();
    assert_eq!(
        object(&fixture.recorded()[1].body).get("response"),
        Some(&value(r#""ab""#))
    );
}

#[tokio::test]
async fn prompt_aporia_build_reads_environment_fallback() {
    let fixture = fixtures::serve_aporia(200, APORIA_ALLOW).await;
    let settings = env_ports(&[
        ("APORIO_API_KEY", "env-key"),
        ("APORIO_API_BASE", &fixture.base),
    ]);
    let (live, _) = live_with(
        settings,
        "aporia-env",
        r#"{"guardrail":"aporia","mode":["during_call"],"default_on":true}"#,
    )
    .await;
    let mut data = object(CHAT_DATA);
    live.moderation(Some(&key("{}")), &mut data, "completion")
        .await
        .unwrap();
    assert_eq!(
        fixture.recorded()[0].header("x-aporia-api-key"),
        Some("env-key")
    );
}

#[tokio::test]
async fn prompt_aporia_build_requires_environment_settings() {
    let (missing_key, _) = try_live(
        ports(),
        "aporia-missing-key",
        r#"{"guardrail":"aporia","mode":["during_call"],"default_on":true}"#,
    )
    .await;
    let Err(error) = missing_key else {
        panic!("expected the missing key to fail the build");
    };
    assert!(matches!(
        &error,
        ClassBuildError::PromptVendor(PromptVendorError::Aporia(
            AporiaGuardrailError::MissingEnvironment {
                name: "APORIO_API_KEY"
            }
        ))
    ));
    assert!(!error.skips_startup());
    let (missing_base, _) = try_live(
        ports(),
        "aporia-missing-base",
        r#"{"guardrail":"aporia","mode":["during_call"],"default_on":true,"api_key":"k"}"#,
    )
    .await;
    let Err(base_error) = missing_base else {
        panic!("expected the missing base to fail the build");
    };
    assert!(matches!(
        &base_error,
        ClassBuildError::PromptVendor(PromptVendorError::Aporia(
            AporiaGuardrailError::MissingEnvironment {
                name: "APORIO_API_BASE"
            }
        ))
    ));
    assert!(!base_error.skips_startup());
}

#[tokio::test]
async fn prompt_aporia_build_rejects_bad_timeout() {
    let (bad, _) = try_live(
        ports(),
        "aporia-timeout",
        r#"{"guardrail":"aporia","mode":["during_call"],"default_on":true,"api_key":"k","api_base":"http://127.0.0.1:9","timeout":-1}"#,
    )
    .await;
    let Err(error) = bad else {
        panic!("expected the timeout to fail the build");
    };
    assert!(matches!(
        &error,
        ClassBuildError::PromptVendor(PromptVendorError::Timeout(..))
    ));
    assert!(error.skips_startup());
}
