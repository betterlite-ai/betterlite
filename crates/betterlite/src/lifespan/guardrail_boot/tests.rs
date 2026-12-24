#![cfg(test)]

mod support;

use std::sync::{Arc, Mutex};

use betterlite_config::sections::guardrail_params::mode::LitellmParamsMode;
use betterlite_config::sections::guardrail_params::records::GuardrailDefinitionLocation;
use betterlite_guardrails::guardrail_initializers::error::InitializerError;
use betterlite_guardrails::guardrail_registry::error::RegistryError;
use betterlite_guardrails::guardrail_registry::handler::locked::initialize_guardrail;
use betterlite_guardrails::guardrail_startup::error::StartupError;
use secrecy::{ExposeSecret, SecretString};

use self::support::{
    FakeStarter, boot_guardrail_config, boot_with_ports, class_ports, config_from,
    config_with_lookup,
};
use super::{GuardrailBootError, start_configured, start_legacy};
use crate::config_boot::test_support::capture_logs;
use crate::lifespan::router_boot::tests::support::{environment, standalone_cache};

const TOOL_POLICY_PRE_CALL: &str = "guardrails:\n  - guardrail_name: policy\n    litellm_params:\n      guardrail: tool_policy\n      mode: pre_call\n";
const HIDE_SECRETS_PRE_CALL: &str = "guardrails:\n  - guardrail_name: hide\n    litellm_params:\n      guardrail: hide-secrets\n      mode: pre_call\n";
const TOOL_POLICY_PRE_MCP_CALL: &str = "guardrails:\n  - guardrail_name: policy\n    litellm_params:\n      guardrail: tool_policy\n      mode: pre_mcp_call\n";
const SCAN_ONLY_WITH_GLOBAL_SKIP: &str = "litellm_settings:\n  skip_tool_message_in_guardrail: true\nguardrails:\n  - guardrail_name: policy\n    litellm_params:\n      guardrail: tool_policy\n      mode: pre_call\n      scan_only_tool_results: true\n";
const SCAN_ONLY_WITHOUT_GLOBAL_SKIP: &str = "guardrails:\n  - guardrail_name: policy\n    litellm_params:\n      guardrail: tool_policy\n      mode: pre_call\n      scan_only_tool_results: true\n";
const LEGACY_TWO_CALLBACKS: &str = "litellm_settings:\n  guardrails:\n    - pii:\n        callbacks: [presidio, lakera_prompt_injection]\n        default_on: true\n        callback_args:\n          presidio:\n            language: en\n";
const LEGACY_LOGGING_ONLY: &str = "litellm_settings:\n  guardrails:\n    - pii:\n        callbacks: [presidio, lakera]\n        default_on: true\n        logging_only: true\n        callback_args:\n          presidio:\n            language: en\n";
const LEGACY_NOT_DEFAULT: &str = "litellm_settings:\n  guardrails:\n    - pii:\n        callbacks: [presidio]\n        callback_args:\n          presidio:\n            language: en\n";

#[tokio::test]
async fn start_configured_registers_the_guardrail_and_returns_router_entry() {
    let config = config_from(TOOL_POLICY_PRE_CALL);
    let env = environment(&[]);
    let boot = boot_guardrail_config(&config, &env);
    let entries = start_configured(&boot, &config.sections.guardrail_params)
        .await
        .expect("the guardrail starts");
    assert_eq!(entries.len(), 1);
    let entry = &entries[0];
    assert_eq!(entry.guardrail_name.as_str(), "policy");
    assert_eq!(entry.guardrail.as_str(), "tool_policy");
    assert_eq!(entry.mode, LitellmParamsMode::One("pre_call".to_owned()));
    assert!(entry.api_key.is_none());
    assert!(entry.api_base.is_none());
    let id = entry
        .id
        .as_deref()
        .expect("the entry carries the assigned id");
    assert!(!id.is_empty());
    let handler = boot.runtime.handler().read().await;
    let held = handler.list_in_memory_guardrails();
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].guardrail_id.as_deref(), Some(id));
    assert_eq!(held[0].guardrail_name.as_str(), "policy");
    assert_eq!(
        handler.get_source(id),
        Some(GuardrailDefinitionLocation::Config)
    );
    assert!(handler.get_config_guardrail_by_id(id).is_some());
    drop(handler);
}

#[tokio::test]
async fn start_configured_stops_on_hide_secrets_enterprise_guardrail() {
    let config = config_from(HIDE_SECRETS_PRE_CALL);
    let env = environment(&[]);
    let boot = boot_guardrail_config(&config, &env);
    let error = start_configured(&boot, &config.sections.guardrail_params)
        .await
        .expect_err("hide-secrets stops startup");
    assert!(matches!(
        &error,
        GuardrailBootError::Startup(StartupError::Guardrail {
            guardrail_name,
            source,
        }) if guardrail_name == "hide"
            && matches!(
                source,
                RegistryError::Enterprise(InitializerError::MissingEnterprisePackage)
            )
    ));
    let shown = error.to_string();
    assert!(
        shown.starts_with(
            "guardrail 'hide' failed to start: Trying to use Secret DetectionMissing litellm-enterprise package"
        ),
        "{shown}"
    );
    let handler = boot.runtime.handler().read().await;
    assert!(handler.list_in_memory_guardrails().is_empty());
    drop(handler);
}

#[tokio::test]
async fn guardrail_environment_reaches_the_handler() {
    let mut config = config_from(TOOL_POLICY_PRE_CALL);
    let guardrail = config
        .sections
        .guardrail_params
        .guardrails
        .first_mut()
        .expect("the configured guardrail loads");
    guardrail.litellm_params.base.fields.api_key = Some(SecretString::from("os.environ/GUARD_KEY"));
    guardrail.litellm_params.base.fields.api_base = Some("os.environ/GUARD_BASE".to_owned());
    let env = environment(&[
        ("GUARD_KEY", "resolved-key"),
        ("GUARD_BASE", "https://guard.example"),
    ]);
    let boot = boot_guardrail_config(&config, &env);
    let entries = start_configured(&boot, &config.sections.guardrail_params)
        .await
        .expect("the guardrail starts");
    assert_eq!(entries.len(), 1);
    let entry = &entries[0];
    assert_eq!(
        entry.api_key.as_ref().map(ExposeSecret::expose_secret),
        Some("resolved-key")
    );
    assert_eq!(entry.api_base.as_deref(), Some("https://guard.example"));
    let handler = boot.runtime.handler().read().await;
    let held = handler.list_in_memory_guardrails();
    drop(handler);
    assert_eq!(held.len(), 1);
    let fields = &held[0].litellm_params.base.fields;
    assert_eq!(
        fields.api_key.as_ref().map(ExposeSecret::expose_secret),
        Some("resolved-key")
    );
    assert_eq!(fields.api_base.as_deref(), Some("https://guard.example"));
}

// the overlay writes Started's live map after boot, so the handler must read that map and not a copy of it
#[tokio::test]
async fn boot_handler_reads_the_class_ports_live_map() {
    let config = config_from(TOOL_POLICY_PRE_CALL);
    let ports = class_ports(&environment(&[]));
    let live_map = Arc::clone(&ports.secrets.environment);
    let boot = boot_with_ports(&config, ports);
    live_map
        .lock()
        .await
        .insert("GUARD_KEY".to_owned(), "written-after-boot".to_owned());
    let mut guardrail = config
        .sections
        .guardrail_params
        .guardrails
        .first()
        .cloned()
        .expect("the configured guardrail loads");
    guardrail.litellm_params.base.fields.api_key = Some(SecretString::from("os.environ/GUARD_KEY"));
    let started = initialize_guardrail(
        boot.runtime.handler(),
        guardrail,
        GuardrailDefinitionLocation::Db,
    )
    .await
    .expect("the guardrail starts after boot");
    assert_eq!(
        started
            .litellm_params
            .base
            .fields
            .api_key
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("written-after-boot")
    );
}

#[tokio::test]
async fn strict_guardrail_modes_skip_an_unsupported_event_hook() {
    let config = config_from(TOOL_POLICY_PRE_MCP_CALL);
    assert!(config.sections.guardrail_modes.strict);
    let env = environment(&[]);
    let boot = boot_guardrail_config(&config, &env);
    let entries = start_configured(&boot, &config.sections.guardrail_params)
        .await
        .expect("the unsupported mode is skipped");
    assert!(entries.is_empty());
    let handler = boot.runtime.handler().read().await;
    assert!(handler.list_in_memory_guardrails().is_empty());
    drop(handler);
}

#[tokio::test]
async fn the_environment_can_disable_strict_guardrail_modes() {
    let config = config_with_lookup(
        TOOL_POLICY_PRE_MCP_CALL,
        &[("LITELLM_STRICT_GUARDRAIL_MODES", "false")],
    );
    assert!(!config.sections.guardrail_modes.strict);
    let env = environment(&[]);
    let boot = boot_guardrail_config(&config, &env);
    let entries = start_configured(&boot, &config.sections.guardrail_params)
        .await
        .expect("the relaxed mode starts");
    assert_eq!(entries.len(), 1);
    assert_eq!(
        entries[0].mode,
        LitellmParamsMode::One("pre_mcp_call".to_owned())
    );
    let handler = boot.runtime.handler().read().await;
    assert_eq!(handler.list_in_memory_guardrails().len(), 1);
    drop(handler);
}

#[tokio::test]
async fn global_skip_tool_message_reaches_the_handler() {
    let config = config_from(SCAN_ONLY_WITH_GLOBAL_SKIP);
    assert!(config.sections.guardrail_message_skip.skip_tool_message);
    let env = environment(&[]);
    let boot = boot_guardrail_config(&config, &env);
    let entries = start_configured(&boot, &config.sections.guardrail_params)
        .await
        .expect("the conflicting guardrail is skipped");
    assert!(entries.is_empty());
    let handler = boot.runtime.handler().read().await;
    assert!(handler.list_in_memory_guardrails().is_empty());
    drop(handler);
}

#[tokio::test]
async fn scan_only_tool_policy_starts_without_the_global_skip() {
    let config = config_from(SCAN_ONLY_WITHOUT_GLOBAL_SKIP);
    assert!(!config.sections.guardrail_message_skip.skip_tool_message);
    let env = environment(&[]);
    let boot = boot_guardrail_config(&config, &env);
    let entries = start_configured(&boot, &config.sections.guardrail_params)
        .await
        .expect("the scan-only guardrail starts");
    assert_eq!(entries.len(), 1);
    let handler = boot.runtime.handler().read().await;
    assert_eq!(handler.list_in_memory_guardrails().len(), 1);
    drop(handler);
}

#[tokio::test]
async fn start_configured_without_guardrails_returns_an_empty_router_list() {
    let config = config_from("{}");
    let env = environment(&[]);
    let boot = boot_guardrail_config(&config, &env);
    let entries = start_configured(&boot, &config.sections.guardrail_params)
        .await
        .expect("nothing starts");
    assert!(entries.is_empty());
    let handler = boot.runtime.handler().read().await;
    assert!(handler.list_in_memory_guardrails().is_empty());
    drop(handler);
}

#[test]
fn start_legacy_calls_the_starter_with_the_plan() {
    let config = config_from(LEGACY_TWO_CALLBACKS);
    let mut starter = FakeStarter::with_started(&["lakera_prompt_injection"]);
    start_legacy(&config.sections.legacy_guardrails, &mut starter)
        .expect("legacy guardrails start");
    assert_eq!(starter.calls.len(), 1);
    assert_eq!(starter.calls[0].callbacks, ["presidio"]);
    let args = serde_json::to_string(&starter.calls[0].callback_args).expect("args serialize");
    assert_eq!(args, r#"{"presidio":{"language":"en"}}"#);
}

#[test]
fn start_legacy_rewrites_logging_only_presidio_even_when_started() {
    let config = config_from(LEGACY_LOGGING_ONLY);
    let mut starter = FakeStarter::with_started(&["presidio"]);
    start_legacy(&config.sections.legacy_guardrails, &mut starter)
        .expect("legacy guardrails start");
    assert_eq!(starter.calls.len(), 1);
    assert_eq!(starter.calls[0].callbacks, ["lakera"]);
    let args = serde_json::to_string(&starter.calls[0].callback_args).expect("args serialize");
    assert_eq!(args, r#"{"presidio":{"logging_only":true}}"#);
}

#[test]
fn start_legacy_skips_the_starter_when_nothing_should_start() {
    let config = config_from(LEGACY_NOT_DEFAULT);
    let mut starter = FakeStarter::with_started(&[]);
    start_legacy(&config.sections.legacy_guardrails, &mut starter).expect("nothing starts");
    assert!(starter.calls.is_empty());
}

#[test]
fn start_legacy_propagates_a_starter_failure() {
    let config = config_from(LEGACY_TWO_CALLBACKS);
    let mut starter = FakeStarter::with_started(&[]);
    starter.fail = true;
    let error = start_legacy(&config.sections.legacy_guardrails, &mut starter)
        .expect_err("the failure stops startup");
    assert!(matches!(
        &error,
        GuardrailBootError::Startup(StartupError::Legacy { message }) if message == "boom"
    ));
    assert_eq!(error.to_string(), "boom");
}

#[tokio::test]
async fn live_usage_reads_the_slot_each_time() {
    let usage = Mutex::new(None);
    assert!(super::rows::live_usage(&usage).is_none());
    let (first, _first_refused) = standalone_cache().await;
    *usage.lock().expect("the usage slot locks") = Some(Arc::clone(&first));
    let held = super::rows::live_usage(&usage).expect("the first cache is read");
    assert!(Arc::ptr_eq(&held, &first));
    let (second, _second_refused) = standalone_cache().await;
    *usage.lock().expect("the usage slot locks") = Some(Arc::clone(&second));
    let replaced = super::rows::live_usage(&usage).expect("the second cache is read");
    assert!(Arc::ptr_eq(&replaced, &second));
    assert!(!Arc::ptr_eq(&replaced, &first));
    *usage.lock().expect("the usage slot locks") = None;
    assert!(super::rows::live_usage(&usage).is_none());
}

#[tokio::test]
async fn publish_change_reads_live_usage_at_each_publish() {
    let (captured, _guard) = capture_logs();
    let usage = Arc::new(Mutex::new(None));
    let publish = super::rows::publish_change(Arc::clone(&usage));
    (publish)("guardrail-none")
        .await
        .expect("the publish completes");
    assert!(!captured.contents().contains("guardrail-none"));
    let (redis, _redis_refused) = standalone_cache().await;
    *usage.lock().expect("the usage slot locks") = Some(redis);
    (publish)("guardrail-live")
        .await
        .expect("the publish completes");
    assert!(
        captured
            .contents()
            .contains("config sync publish for guardrail-live failed"),
        "{}",
        captured.contents()
    );
    *usage.lock().expect("the usage slot locks") = None;
    (publish)("guardrail-cleared")
        .await
        .expect("the publish completes");
    assert!(!captured.contents().contains("guardrail-cleared"));
}
