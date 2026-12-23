use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;
use betterlite_guardrails::guardrail_registry::classes::prompt_vendor_error::PromptVendorError;
use betterlite_guardrails::javelin::error::JavelinInitializationError;

use super::super::{PRE, overrides};
use super::fixtures;
use super::test_ports::{key, live_with, ports, secret_ports, try_live};
use super::vendor_support::{
    CHAT_DATA, applied_guardrails, detail_text, http_failure, object, run_pre, value, vendor_name,
};

const JAVELIN_ALLOW: &str = r#"{"assessments":[]}"#;
const JAVELIN_BLOCK: &str = r#"{"assessments":[{"prompt_injection":{"request_reject":true,"results":{"reject_prompt":"blocked by javelin"}}}]}"#;
const JAVELIN_DEFAULT_BLOCK: &str =
    r#"{"assessments":[{"prompt_injection":{"request_reject":true}}]}"#;

async fn build_error(id: &str, config: &str) -> ClassBuildError {
    let (result, _) = try_live(ports(), id, config).await;
    let Err(error) = result else {
        panic!("expected the guardrail build to fail");
    };
    error
}

fn assert_invalid_param(error: &ClassBuildError, field: &'static str) {
    let ClassBuildError::PromptVendor(PromptVendorError::InvalidParam(name, _)) = error else {
        panic!("expected an invalid {field} error");
    };
    assert_eq!(*name, field);
    assert!(error.skips_startup());
}

#[tokio::test]
async fn prompt_javelin_builds_with_class_and_overrides() {
    let settings = secret_ports(&[("JAVELIN_API_KEY", "javelin-secret")]);
    let (live, _) = live_with(
        settings,
        "javelin-build",
        r#"{"guardrail":"javelin","mode":"pre_call","default_on":true,"guard_name":"trustsafety"}"#,
    )
    .await;
    assert_eq!(vendor_name(&live), "JavelinGuardrail");
    assert_eq!(live.overrides(), overrides(PRE));
    assert!(!live.overrides().apply_guardrail);
}

#[tokio::test]
async fn prompt_javelin_pre_call_reads_secrets_and_sends_guard_request() {
    let fixture = fixtures::serve_javelin(200, JAVELIN_ALLOW).await;
    let base = format!("{}/", fixture.base);
    let settings = secret_ports(&[
        ("JAVELIN_API_KEY", "javelin-secret"),
        ("JAVELIN_API_BASE", &base),
    ]);
    let (live, _) = live_with(
        settings,
        "javelin-pre-allow",
        r#"{"guardrail":"javelin","mode":"pre_call","default_on":true,"guard_name":"trustsafety","application":"app-1","metadata":{"team":"a","standard_logging_guardrail_information":"drop"},"config":{"threshold":1}}"#,
    )
    .await;
    let mut data = object(CHAT_DATA);
    let returned = run_pre(&live, &key("{}"), &mut data, "completion")
        .await
        .unwrap();
    assert!(returned.contains_key("messages"));
    let requests = fixture.recorded();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/v1/guardrail/trustsafety/apply");
    assert_eq!(
        requests[0].header("x-javelin-apikey"),
        Some("javelin-secret")
    );
    assert_eq!(requests[0].header("x-javelin-application"), Some("app-1"));
    assert_eq!(
        object(&requests[0].body),
        object(r#"{"input":{"text":"hello"},"config":{"threshold":1},"metadata":{"team":"a"}}"#)
    );
    assert_eq!(
        applied_guardrails(&returned),
        vec!["guard-javelin-pre-allow".to_owned()]
    );
}

#[tokio::test]
async fn prompt_javelin_pre_call_blocks_with_reject_prompt_detail() {
    let fixture = fixtures::serve_javelin(200, JAVELIN_BLOCK).await;
    let (live, _) = live_with(
        secret_ports(&[
            ("JAVELIN_API_KEY", "javelin-secret"),
            ("JAVELIN_API_BASE", &fixture.base),
        ]),
        "javelin-pre-block",
        r#"{"guardrail":"javelin","mode":"pre_call","default_on":true,"guard_name":"trustsafety"}"#,
    )
    .await;
    let mut data = object(CHAT_DATA);
    let (status, detail) = http_failure(run_pre(&live, &key("{}"), &mut data, "completion").await);
    assert_eq!(status, 500);
    assert_eq!(
        detail_text(&detail, "error"),
        Some("Violated guardrail policy")
    );
    assert_eq!(
        detail_text(&detail, "reject_prompt"),
        Some("blocked by javelin")
    );
    assert_eq!(
        detail.get("javelin_guardrail_response"),
        Some(&value(JAVELIN_BLOCK))
    );
    assert!(applied_guardrails(&data).is_empty());
}

#[tokio::test]
async fn prompt_javelin_pre_call_uses_default_reject_prompt_when_missing() {
    let fixture = fixtures::serve_javelin(200, JAVELIN_DEFAULT_BLOCK).await;
    let (live, _) = live_with(
        secret_ports(&[
            ("JAVELIN_API_KEY", "javelin-secret"),
            ("JAVELIN_API_BASE", &fixture.base),
        ]),
        "javelin-default-block",
        r#"{"guardrail":"javelin","mode":"pre_call","default_on":true,"guard_name":"trustsafety"}"#,
    )
    .await;
    let mut data = object(CHAT_DATA);
    let (status, detail) = http_failure(run_pre(&live, &key("{}"), &mut data, "completion").await);
    assert_eq!(status, 500);
    assert_eq!(
        detail_text(&detail, "reject_prompt"),
        Some("Request blocked by Javelin guardrails due to guard-javelin-default-block violation.")
    );
}

#[tokio::test]
async fn prompt_javelin_pre_call_skips_requests_without_user_message() {
    let fixture = fixtures::serve_javelin(200, JAVELIN_BLOCK).await;
    let config = format!(
        r#"{{"guardrail":"javelin","mode":"pre_call","default_on":true,"guard_name":"trustsafety","api_base":"{}"}}"#,
        fixture.base
    );
    let settings = secret_ports(&[("JAVELIN_API_KEY", "javelin-secret")]);
    let (live, _) = live_with(settings, "javelin-skip", &config).await;
    let caller = key("{}");
    let mut missing = object(r#"{"model":"gpt"}"#);
    run_pre(&live, &caller, &mut missing, "completion")
        .await
        .unwrap();
    let mut null = object(r#"{"model":"gpt","messages":null}"#);
    run_pre(&live, &caller, &mut null, "completion")
        .await
        .unwrap();
    let mut assistant =
        object(r#"{"model":"gpt","messages":[{"role":"assistant","content":"hello"}]}"#);
    let returned = run_pre(&live, &caller, &mut assistant, "completion")
        .await
        .unwrap();
    assert_eq!(fixture.requests(), 0);
    assert!(applied_guardrails(&returned).is_empty());
    assert!(applied_guardrails(&missing).is_empty());
    assert!(applied_guardrails(&null).is_empty());
}

#[tokio::test]
async fn prompt_javelin_pre_call_fails_open_on_upstream_http_error() {
    let fixture = fixtures::serve_javelin(500, JAVELIN_BLOCK).await;
    let settings = secret_ports(&[
        ("JAVELIN_API_KEY", "javelin-secret"),
        ("JAVELIN_API_BASE", &fixture.base),
    ]);
    let (live, _) = live_with(
        settings,
        "javelin-failopen",
        r#"{"guardrail":"javelin","mode":"pre_call","default_on":true,"guard_name":"trustsafety"}"#,
    )
    .await;
    let mut data = object(CHAT_DATA);
    let returned = run_pre(&live, &key("{}"), &mut data, "completion")
        .await
        .unwrap();
    assert!(returned.contains_key("messages"));
    assert_eq!(fixture.requests(), 1);
    assert_eq!(
        applied_guardrails(&returned),
        vec!["guard-javelin-failopen".to_owned()]
    );
}

#[tokio::test]
async fn prompt_javelin_extra_fields_override_secret_base_and_key() {
    let allow = fixtures::serve_javelin(200, JAVELIN_ALLOW).await;
    let blocked = fixtures::serve_javelin(500, JAVELIN_BLOCK).await;
    let settings = secret_ports(&[
        ("JAVELIN_API_KEY", "javelin-secret"),
        ("JAVELIN_API_BASE", &blocked.base),
    ]);
    let config = format!(
        r#"{{"guardrail":"javelin","mode":"pre_call","default_on":true,"guard_name":"trustsafety","api_key":"explicit-key","api_base":"{}","api_version":"v2"}}"#,
        allow.base
    );
    let (live, _) = live_with(settings, "javelin-override", &config).await;
    let mut data = object(CHAT_DATA);
    run_pre(&live, &key("{}"), &mut data, "completion")
        .await
        .unwrap();
    let requests = allow.recorded();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/v2/guardrail/trustsafety/apply");
    assert_eq!(requests[0].header("x-javelin-apikey"), Some("explicit-key"));
    assert_eq!(blocked.requests(), 0);
}

#[tokio::test]
async fn prompt_javelin_build_requires_guard_name_and_valid_objects() {
    let missing = build_error(
        "javelin-missing",
        r#"{"guardrail":"javelin","mode":"pre_call","default_on":true}"#,
    )
    .await;
    assert!(matches!(
        &missing,
        ClassBuildError::PromptVendor(PromptVendorError::Javelin(
            JavelinInitializationError::MissingGuardName
        ))
    ));
    assert!(!missing.skips_startup());
    assert_invalid_param(
        &build_error(
            "javelin-metadata",
            r#"{"guardrail":"javelin","mode":"pre_call","default_on":true,"guard_name":"trustsafety","metadata":7}"#,
        )
        .await,
        "metadata",
    );
    assert_invalid_param(
        &build_error(
            "javelin-config",
            r#"{"guardrail":"javelin","mode":"pre_call","default_on":true,"guard_name":"trustsafety","config":"bad"}"#,
        )
        .await,
        "config",
    );
}

#[tokio::test]
async fn prompt_javelin_build_validates_scalar_fields_and_timeout() {
    assert_invalid_param(
        &build_error(
            "javelin-app",
            r#"{"guardrail":"javelin","mode":"pre_call","default_on":true,"guard_name":"trustsafety","application":7}"#,
        )
        .await,
        "application",
    );
    assert_invalid_param(
        &build_error(
            "javelin-version",
            r#"{"guardrail":"javelin","mode":"pre_call","default_on":true,"guard_name":"trustsafety","api_version":true}"#,
        )
        .await,
        "api_version",
    );
    let timeout = build_error(
        "javelin-timeout",
        r#"{"guardrail":"javelin","mode":"pre_call","default_on":true,"guard_name":"trustsafety","timeout":-1}"#,
    )
    .await;
    assert!(matches!(
        &timeout,
        ClassBuildError::PromptVendor(PromptVendorError::Timeout("timeout", _))
    ));
    assert!(timeout.skips_startup());
}
