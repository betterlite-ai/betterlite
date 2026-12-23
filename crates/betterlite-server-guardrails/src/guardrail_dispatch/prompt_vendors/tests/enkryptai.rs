use std::collections::BTreeMap;
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::enkryptai_detection::DEFAULT_API_BASE;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::contract::GuardrailContract as _;
use betterlite_guardrails::guardrail_base::inputs::GuardrailApiInputs;
use betterlite_guardrails::guardrail_message_scope::StreamItem;
use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;
use betterlite_guardrails::guardrail_registry::classes::prompt_vendor_error::PromptVendorError;
use rstest::rstest;
use secrecy::ExposeSecret as _;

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
    let Err(error) = bad else {
        panic!("expected the timeout to fail the build");
    };
    assert!(matches!(
        &error,
        ClassBuildError::PromptVendor(PromptVendorError::Timeout(..))
    ));
    assert!(error.skips_startup());
}

#[test]
fn prompt_enkryptai_config_loads_defaults_and_the_environment_key() {
    let lookup = BTreeMap::from([("ENKRYPTAI_API_KEY".to_owned(), "env-key".to_owned())]);
    let source =
        "guardrails:\n  - guardrail_name: guard\n    litellm_params:\n      guardrail: enkryptai\n";
    let config = ConfigLoader { lookup }.load(source).expect("config");
    let configured = &config.sections.enkryptai_detection.guardrails[0];
    assert_eq!(configured.api_key.expose_secret(), "env-key");
    assert_eq!(configured.api_base, DEFAULT_API_BASE);
    assert_eq!(configured.policy_name, None);
    assert!(configured.block_on_violation);
    assert_eq!(configured.guardrail_name, "guard");
}

#[test]
fn prompt_enkryptai_config_reads_the_api_base_environment() {
    let lookup = BTreeMap::from([
        ("ENKRYPTAI_API_KEY".to_owned(), "env-key".to_owned()),
        (
            "ENKRYPTAI_API_BASE".to_owned(),
            "http://enkrypt.test".to_owned(),
        ),
    ]);
    let source =
        "guardrails:\n  - guardrail_name: guard\n    litellm_params:\n      guardrail: enkryptai\n";
    let config = ConfigLoader { lookup }.load(source).expect("config");
    let configured = &config.sections.enkryptai_detection.guardrails[0];
    assert_eq!(configured.api_base, "http://enkrypt.test");
}

#[test]
fn prompt_enkryptai_config_reads_the_timeout() {
    let source = "guardrails:\n  - guardrail_name: guard\n    litellm_params:\n      guardrail: enkryptai\n      api_key: key\n      timeout: '2.5'\n";
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(source)
    .expect("config");
    assert_eq!(
        config.sections.enkryptai_detection.guardrails[0].timeout,
        Duration::from_millis(2500)
    );
    let defaults = "guardrails:\n  - guardrail_name: guard\n    litellm_params:\n      guardrail: enkryptai\n      api_key: key\n";
    let loaded = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(defaults)
    .expect("config");
    assert_eq!(
        loaded.sections.enkryptai_detection.guardrails[0].timeout,
        Duration::from_secs(600)
    );
}

#[test]
fn prompt_enkryptai_config_rejects_a_missing_api_key() {
    let source =
        "guardrails:\n  - guardrail_name: guard\n    litellm_params:\n      guardrail: enkryptai\n";
    let error = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(source)
    .expect_err("missing key");
    assert!(error.to_string().contains("ENKRYPTAI_API_KEY"));
}

#[test]
fn prompt_enkryptai_config_uses_the_environment_for_an_empty_configured_key() {
    let lookup = BTreeMap::from([("ENKRYPTAI_API_KEY".to_owned(), "env-key".to_owned())]);
    let source = "guardrails:\n  - guardrail_name: guard\n    litellm_params:\n      guardrail: enkryptai\n      api_key: ''\n";
    let config = ConfigLoader { lookup }.load(source).expect("config");
    assert_eq!(
        config.sections.enkryptai_detection.guardrails[0]
            .api_key
            .expose_secret(),
        "env-key"
    );
}

#[rstest]
#[case::integer("3", Duration::from_secs(3))]
#[case::decimal("0.5", Duration::from_millis(500))]
#[case::flag("true", Duration::from_secs(1))]
#[case::padded_text("' 7 '", Duration::from_secs(7))]
#[case::empty_text("''", Duration::from_secs(600))]
#[case::null("null", Duration::from_secs(600))]
fn prompt_enkryptai_config_reads_each_timeout_form(
    #[case] value: &str,
    #[case] expected: Duration,
) {
    let source = format!(
        "guardrails:\n  - guardrail_name: guard\n    litellm_params:\n      guardrail: enkryptai\n      api_key: key\n      timeout: {value}\n"
    );
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&source)
    .expect("config");
    assert_eq!(
        config.sections.enkryptai_detection.guardrails[0].timeout,
        expected
    );
}

#[test]
fn prompt_enkryptai_config_rejects_a_negative_timeout() {
    let source = "guardrails:\n  - guardrail_name: guard\n    litellm_params:\n      guardrail: enkryptai\n      api_key: key\n      timeout: -1\n";
    let error = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(source)
    .expect_err("negative timeout");
    assert!(
        error
            .to_string()
            .contains("timeout must be a finite nonnegative duration")
    );
}

#[test]
fn prompt_enkryptai_config_rejects_an_invalid_timeout() {
    let source = "guardrails:\n  - guardrail_name: guard\n    litellm_params:\n      guardrail: enkryptai\n      api_key: key\n      timeout: nope\n";
    let error = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(source)
    .expect_err("invalid timeout");
    assert!(error.to_string().contains("timeout must be numeric"));
}

#[test]
fn prompt_enkryptai_config_treats_an_empty_environment_value_as_unset() {
    let lookup = BTreeMap::from([("ENKRYPTAI_API_KEY".to_owned(), String::new())]);
    let source =
        "guardrails:\n  - guardrail_name: guard\n    litellm_params:\n      guardrail: enkryptai\n";
    let error = ConfigLoader { lookup }.load(source).expect_err("empty key");
    assert!(error.to_string().contains("ENKRYPTAI_API_KEY"));
}

#[test]
fn prompt_enkryptai_config_accepts_the_unused_detection_fields() {
    let source = "guardrails:\n  - guardrail_name: guard\n    litellm_params:\n      guardrail: enkryptai\n      api_key: key\n      policy_name: policy-a\n      deployment_name: deploy\n      block_on_violation: false\n      detectors:\n        nsfw:\n          enabled: true\n";
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(source)
    .expect("config");
    let configured = &config.sections.enkryptai_detection.guardrails[0];
    assert_eq!(configured.policy_name.as_deref(), Some("policy-a"));
    assert_eq!(configured.deployment_name.as_deref(), Some("deploy"));
    assert!(!configured.block_on_violation);
    assert!(configured.detectors.is_some());
}

#[test]
fn prompt_enkryptai_config_treats_an_empty_policy_name_as_unset() {
    let source = "guardrails:\n  - guardrail_name: guard\n    litellm_params:\n      guardrail: enkryptai\n      api_key: key\n      policy_name: ''\n";
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(source)
    .expect("config");
    assert_eq!(
        config.sections.enkryptai_detection.guardrails[0].policy_name,
        None
    );
}

#[test]
fn prompt_enkryptai_config_never_shows_the_api_key_in_debug() {
    let lookup = BTreeMap::from([("ENKRYPTAI_API_KEY".to_owned(), "super-secret".to_owned())]);
    let source =
        "guardrails:\n  - guardrail_name: guard\n    litellm_params:\n      guardrail: enkryptai\n";
    let config = ConfigLoader { lookup }.load(source).expect("config");
    let configured = &config.sections.enkryptai_detection.guardrails[0];
    assert!(!format!("{configured:?}").contains("super-secret"));
}

#[test]
fn prompt_enkryptai_config_keeps_other_guardrails_out() {
    let source = "guardrails:\n  - guardrail_name: other\n    litellm_params:\n      guardrail: lasso\n      api_key: key\n  - guardrail_name: guard\n    litellm_params:\n      guardrail: enkryptai\n      api_key: key\n";
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(source)
    .expect("config");
    let guardrails = &config.sections.enkryptai_detection.guardrails;
    assert_eq!(guardrails.len(), 1);
    assert_eq!(guardrails[0].guardrail_name, "guard");
}
