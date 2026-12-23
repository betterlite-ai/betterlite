use std::sync::Arc;
use std::time::Duration;

use betterlite_auth::session_token_codec::record::SessionRecord;
use betterlite_config::sections::guardrail_params::records::GuardrailEventHooks::{
    PostCall, PreCall,
};
use betterlite_guardrails::aim::error::AimError;
use betterlite_guardrails::aporia_guardrail::error::AporiaGuardrailError;
use betterlite_guardrails::cato::error::CatoError;
use betterlite_guardrails::dynamoai::error::DynamoAiError;
use betterlite_guardrails::enkryptai::error::EnkryptAiError;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_message_scope::StreamItem;
use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;
use betterlite_guardrails::guardrail_registry::classes::prompt_vendor_error::PromptVendorError;
use betterlite_guardrails::javelin::error::JavelinInitializationError;
use reqwest::StatusCode;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::sync::mpsc;

use super::super::{
    SharedEnvironment, api_base_or_default, forward_items, forward_raw, key_text,
    optional_duration, qualified_api_key, should_run,
};
use super::test_ports::{base_for, env_ports, key, key_map, one_mode};
use super::vendor_support::{object, value};

fn check_skip(error: PromptVendorError, expected: bool) {
    assert_eq!(error.skips_startup(), expected);
    let wrapped = ClassBuildError::PromptVendor(error);
    assert_eq!(wrapped.skips_startup(), expected);
}

#[test]
fn prompt_startup_aim_and_aporia_errors_follow_missing_rules() {
    check_skip(PromptVendorError::Aim(AimError::MissingSecrets), false);
    check_skip(
        PromptVendorError::Aim(AimError::HttpStatus(StatusCode::BAD_GATEWAY)),
        true,
    );
    check_skip(
        PromptVendorError::Aporia(AporiaGuardrailError::MissingEnvironment {
            name: "APORIO_API_KEY",
        }),
        false,
    );
    check_skip(
        PromptVendorError::Aporia(AporiaGuardrailError::HttpStatus {
            status: StatusCode::BAD_GATEWAY,
        }),
        true,
    );
}

#[test]
fn prompt_startup_cato_and_javelin_errors_follow_missing_rules() {
    check_skip(PromptVendorError::Cato(CatoError::MissingApiKey), false);
    check_skip(
        PromptVendorError::Cato(CatoError::HttpStatus {
            status: StatusCode::BAD_GATEWAY,
        }),
        true,
    );
    check_skip(
        PromptVendorError::Javelin(JavelinInitializationError::MissingGuardName),
        false,
    );
}

#[test]
fn prompt_startup_other_vendor_and_parse_errors_skip_startup() {
    check_skip(
        PromptVendorError::DynamoAi(DynamoAiError::Blocked {
            message: "blocked".to_owned(),
        }),
        true,
    );
    check_skip(
        PromptVendorError::EnkryptAi(EnkryptAiError::Detected {
            message: "blocked".to_owned(),
        }),
        true,
    );
    check_skip(
        PromptVendorError::EnkryptAi(EnkryptAiError::MalformedResponse),
        true,
    );
    let timeout = Duration::try_from_secs_f64(-1.0_f64).unwrap_err();
    check_skip(PromptVendorError::Timeout("timeout", timeout), true);
    check_skip(
        PromptVendorError::MissingApiKey {
            vendor: "DynamoAI",
            variable: "DYNAMOAI_API_KEY",
        },
        true,
    );
    check_skip(
        PromptVendorError::InvalidParam("metadata", "expected an object".to_owned()),
        true,
    );
}

#[test]
fn prompt_startup_optional_duration_parses_and_rejects() {
    assert_eq!(optional_duration(None, "timeout").unwrap(), None);
    assert_eq!(
        optional_duration(Some(2.5_f64), "timeout").unwrap(),
        Some(Duration::from_millis(2500))
    );
    let error = optional_duration(Some(-1.0_f64), "timeout").unwrap_err();
    assert!(matches!(error, PromptVendorError::Timeout("timeout", _)));
}

#[test]
fn prompt_startup_qualified_api_key_prefers_explicit_and_falls_back() {
    let ports = env_ports(&[("VENDOR_API_KEY", "env-key")]);
    let environment = SharedEnvironment(Arc::clone(&ports.environment));
    let explicit = SecretString::from("explicit-key".to_owned());
    let chosen =
        qualified_api_key(&environment, Some(&explicit), "Vendor", "VENDOR_API_KEY").unwrap();
    assert_eq!(chosen.expose_secret(), "explicit-key");
    let empty = SecretString::from(String::new());
    let fallback =
        qualified_api_key(&environment, Some(&empty), "Vendor", "VENDOR_API_KEY").unwrap();
    assert_eq!(fallback.expose_secret(), "env-key");
    let missing = qualified_api_key(&environment, None, "Vendor", "VENDOR_API_KEY").unwrap();
    assert_eq!(missing.expose_secret(), "env-key");
    let empty_ports = env_ports(&[("VENDOR_API_KEY", "")]);
    let empty_env = SharedEnvironment(Arc::clone(&empty_ports.environment));
    let error = qualified_api_key(&empty_env, None, "Vendor", "VENDOR_API_KEY").unwrap_err();
    assert!(matches!(
        error,
        PromptVendorError::MissingApiKey {
            vendor: "Vendor",
            variable: "VENDOR_API_KEY"
        }
    ));
}

#[test]
fn prompt_startup_api_base_prefers_explicit_then_env_then_default() {
    let ports = env_ports(&[("VENDOR_API_BASE", "http://env")]);
    let environment = SharedEnvironment(Arc::clone(&ports.environment));
    assert_eq!(
        api_base_or_default(
            &environment,
            Some("http://explicit"),
            "VENDOR_API_BASE",
            "http://default"
        ),
        "http://explicit"
    );
    assert_eq!(
        api_base_or_default(&environment, Some(""), "VENDOR_API_BASE", "http://default"),
        "http://env"
    );
    assert_eq!(
        api_base_or_default(&environment, None, "VENDOR_API_BASE", "http://default"),
        "http://env"
    );
    let empty_ports = env_ports(&[("VENDOR_API_BASE", "")]);
    let empty_env = SharedEnvironment(Arc::clone(&empty_ports.environment));
    assert_eq!(
        api_base_or_default(&empty_env, None, "VENDOR_API_BASE", "http://default"),
        "http://default"
    );
}

#[test]
fn prompt_startup_key_alias_and_key_text_extract_caller_fields() {
    let with_alias = key(r#"{"key_alias":"alias-1"}"#);
    assert_eq!(
        SessionRecord::from_auth(&with_alias).key_alias,
        Some("alias-1".to_owned())
    );
    let without = key("{}");
    assert_eq!(SessionRecord::from_auth(&without).key_alias, None);
    let populated =
        key_map(r#"{"key_alias":"alias-2","user_email":"user@example.com","empty":""}"#);
    assert_eq!(
        key_text(&populated, "key_alias"),
        Some("alias-2".to_owned())
    );
    assert_eq!(
        key_text(&populated, "user_email"),
        Some("user@example.com".to_owned())
    );
    assert_eq!(key_text(&populated, "empty"), None);
    assert_eq!(key_text(&populated, "missing"), None);
    let numeric = key_map(r#"{"key_alias":7}"#);
    assert_eq!(key_text(&numeric, "key_alias"), None);
}

#[test]
fn prompt_startup_should_run_gate_checks_mode_and_requests() {
    let mut base = base_for("guard-x", one_mode("pre_call"));
    assert_eq!(should_run(&base, &object("{}"), PreCall), Ok(false));
    let requested = object(r#"{"metadata":{"guardrails":["guard-x"]}}"#);
    assert_eq!(should_run(&base, &requested, PreCall), Ok(true));
    assert_eq!(should_run(&base, &requested, PostCall), Ok(false));
    let bad = object(r#"{"guardrails":"bad"}"#);
    let error = should_run(&base, &bad, PreCall).unwrap_err();
    assert!(matches!(error, GuardrailFailure::Http { status: 400, .. }));
    base.settings.default_on = true;
    assert_eq!(should_run(&base, &object("{}"), PreCall), Ok(true));
}

#[tokio::test]
async fn prompt_startup_forward_items_delivers_and_stops_when_closed() {
    let (output, mut receiver) = mpsc::channel(4);
    let items = vec![StreamItem::Json(value("1")), StreamItem::Json(value("2"))];
    forward_items(&output, items.clone()).await;
    assert_eq!(receiver.recv().await, Some(items[0].clone()));
    assert_eq!(receiver.recv().await, Some(items[1].clone()));
    drop(receiver);
    forward_items(&output, items).await;
}

#[tokio::test]
async fn prompt_startup_forward_raw_delivers_and_stops_when_closed() {
    let (raw_output, mut raw_receiver) = mpsc::channel(4);
    let (raw_input, input_receiver) = mpsc::channel(4);
    raw_input.send(StreamItem::Json(value("3"))).await.unwrap();
    raw_input.send(StreamItem::Json(value("4"))).await.unwrap();
    drop(raw_input);
    forward_raw(input_receiver, raw_output).await;
    assert_eq!(
        raw_receiver.recv().await,
        Some(StreamItem::Json(value("3")))
    );
    assert_eq!(
        raw_receiver.recv().await,
        Some(StreamItem::Json(value("4")))
    );
    assert_eq!(raw_receiver.recv().await, None);
    let (closed_output, closed_receiver) = mpsc::channel(4);
    drop(closed_receiver);
    let (closed_input, closed_receiver_input) = mpsc::channel(4);
    closed_input
        .send(StreamItem::Json(value("5")))
        .await
        .unwrap();
    drop(closed_input);
    forward_raw(closed_receiver_input, closed_output).await;
}
