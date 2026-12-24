#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_logging::callback_logger::resolver::LoggerResolver;
use betterlite_logging::cold_storage_key::{ColdStorageLocator, ColdStorageTarget};
use betterlite_logging::logging_streams::assembler::ChatStreamAssembler;
use betterlite_logging::logging_success::handler::SuccessHandler;
use betterlite_logging::logging_success::ports::StandardPayloadBuilder;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::registry::phases::{CallbackList, CallbackPhase};
use betterlite_logging::s3_transport::options::PartitionGranularity;
use betterlite_models::decisions::Json;
use chrono::DateTime;
use tokio::time::timeout;

use super::{start_logging, success_inputs};
use crate::api::anthropic_messages_routes::tests::support::logging_state;
use crate::app::tests::started_state;
use crate::proxy_logging::adapters::limiter::loggers::logger_identity;
use crate::routes::tests::state_for;
use crate::routing::routing_budgets::logger::CALLBACK_NAME;
use crate::state::logging_wiring;

const CONFIG: &str = r#"
model_list:
  - {model_name: g, litellm_params: {model: openai/m, api_key: k}}
litellm_settings:
  turn_off_message_logging: true
  standard_logging_payload_excluded_fields: ["messages", "response"]
  log_client_error_tracebacks: true
"#;
const COLD_STORAGE_CONFIG: &str = "litellm_settings:\n  cold_storage_custom_logger: s3_v2\n";
const ARCHIVE_CONFIG: &str = "litellm_settings:\n  cold_storage_custom_logger: s3_v2\ncallback_settings:\n  s3_v2:\n    s3_bucket_name: logs\n    s3_region_name: us-east-1\n    s3_endpoint_url: http://127.0.0.1:9000\n    s3_path: archive\n    s3_aws_access_key_id: AKIDTEST\n    s3_aws_secret_access_key: secrettest\n";
const REPLY: &str = r#"{"id": "chatcmpl-cold", "object": "chat.completion", "model": "fixture-model", "choices": [{"index": 0, "message": {"role": "assistant", "content": "hello"}}], "usage": {"prompt_tokens": 2, "completion_tokens": 3, "total_tokens": 5}}"#;

fn loaded(source: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)
    .unwrap()
}

async fn stamped_key(source: &str) -> Option<String> {
    let state = state_for(&loaded(source));
    let wiring = start_logging(
        &state,
        CallbackRegistry::new(16),
        Arc::new(ChatStreamAssembler),
    )
    .expect("the logging parts start");
    let reply: Json = serde_json::from_str(REPLY).unwrap();
    let start = DateTime::parse_from_rfc3339("2024-01-01T00:00:00+00:00").unwrap();
    let end = DateTime::parse_from_rfc3339("2024-01-01T00:00:01+00:00").unwrap();
    let payload = StandardPayloadBuilder::build(
        wiring.success.payload_builder.as_ref(),
        &logging_state(),
        &reply,
        start,
        end,
    )
    .expect("the payload builds");
    wiring.pipeline.stop().await;
    payload.metadata.cold_storage_object_key
}

fn loaded(source: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)
    .unwrap()
}

#[tokio::test]
async fn start_logging_reads_the_handler_settings_from_the_config() {
    let state = state_for(&loaded(CONFIG));
    let wiring = start_logging(
        &state,
        CallbackRegistry::new(16),
        Arc::new(ChatStreamAssembler),
    )
    .expect("the logging parts start");
    assert_eq!(
        wiring.success.excluded_fields,
        vec!["messages".to_owned(), "response".to_owned()]
    );
    let privacy = wiring.success.privacy.current();
    assert!(privacy.turn_off_message_logging);
    assert!(!privacy.redact_user_api_key_info);
    let known = wiring.success.known_callback.as_ref();
    assert!(known("langfuse"));
    assert!(!known("my_custom_callback"));
    wiring.pipeline.stop().await;
}

#[tokio::test]
async fn db_override_turn_off_message_logging_payload() {
    let state = state_for(&loaded(""));
    let wiring = start_logging(
        &state,
        CallbackRegistry::new(16),
        Arc::new(ChatStreamAssembler),
    )
    .expect("the logging parts start");
    let handler = wiring.success.as_ref();
    assert!(
        !SuccessHandler::from(handler)
            .privacy
            .turn_off_message_logging
    );
    let overrides = &state.shared.config_sync.runtime_overrides;
    overrides.set("turn_off_message_logging", JsonValue::Bool(true));
    assert!(
        SuccessHandler::from(handler)
            .privacy
            .turn_off_message_logging,
        "the next success event redacts its messages"
    );
    overrides.set(
        "turn_off_message_logging",
        JsonValue::String("yes".to_owned()),
    );
    assert!(
        !SuccessHandler::from(handler)
            .privacy
            .turn_off_message_logging,
        "a stored value that does not parse keeps the startup flag"
    );
}

#[tokio::test]
async fn cold_storage_stamps_the_object_key_when_configured() {
    let key = stamped_key(COLD_STORAGE_CONFIG).await;
    assert_eq!(
        key.as_deref(),
        Some("2024-01-01/time-00-00-00-000000_chatcmpl-cold.json")
    );
}

#[tokio::test]
async fn cold_storage_stamps_nothing_without_the_setting() {
    assert_eq!(stamped_key("").await, None);
}

#[tokio::test]
async fn cold_storage_reads_the_slot_catalog() {
    let state = state_for(&loaded(ARCHIVE_CONFIG));
    let resolver = state.callback_loggers.resolver();
    let built = LoggerResolver::resolve(resolver.as_ref(), "s3_v2", &BTreeMap::new())
        .expect("the s3_v2 logger resolves");
    assert!(built.is_some());
    let inputs = success_inputs(&state).expect("the success inputs build");
    let locator = inputs
        .payload
        .sources
        .cold_storage
        .as_ref()
        .expect("the success payload has a cold storage locator");
    assert_eq!(
        ColdStorageLocator::locate(locator.as_ref()),
        Some(ColdStorageTarget {
            s3_path: "archive".to_owned(),
            partition_granularity: PartitionGranularity::Day,
        })
    );
    let tracker = state.shared.http.tracker.clone();
    state.shared.shutdown.start_shutdown();
    tracker.close();
    timeout(Duration::from_secs(1), tracker.wait())
        .await
        .expect("the flush loop stops on shutdown");
}

const BUDGETED_CALLBACKS: &str = "litellm_settings:\n  callbacks: [prometheus]\nrouter_settings:\n  provider_budget_config:\n    openai: {budget_limit: 10, time_period: 1d}\n";

#[tokio::test]
async fn registry_lists_the_budget_limiter() {
    let state = started_state(&loaded(BUDGETED_CALLBACKS)).await;
    let wiring = logging_wiring::Slot::wiring(&state).unwrap();
    let registry = &wiring.success.registry;
    let classes: Vec<&str> = registry
        .list_identities(CallbackList::Callbacks)
        .iter()
        .map(|identity| identity.class_name.as_str())
        .collect();
    let limiter = logger_identity("success").class_name;
    let budget = classes
        .iter()
        .position(|class| *class == CALLBACK_NAME)
        .unwrap();
    let configured = classes
        .iter()
        .position(|class| *class == "prometheus")
        .unwrap();
    let first_limiter = classes.iter().position(|class| *class == limiter).unwrap();
    // after the configured callbacks, before the proxy hooks _add_proxy_hooks appends
    assert!(configured < budget && budget < first_limiter, "{classes:?}");
    assert_eq!(
        classes
            .iter()
            .filter(|class| **class == CALLBACK_NAME)
            .count(),
        1
    );
    let held = registry
        .loggers(CallbackPhase::Success)
        .iter()
        .filter(|logger| logger.callback_name() == CALLBACK_NAME)
        .count();
    assert_eq!(held, 1);
    wiring.pipeline.stop().await;
}

#[tokio::test]
async fn registry_lists_the_budget_limiter_only_with_budgets() {
    let state = started_state(&loaded("litellm_settings:\n  callbacks: [prometheus]\n")).await;
    let wiring = logging_wiring::Slot::wiring(&state).unwrap();
    let registry = &wiring.success.registry;
    assert!(
        registry
            .list_identities(CallbackList::Callbacks)
            .iter()
            .all(|identity| identity.class_name != CALLBACK_NAME)
    );
    assert!(
        registry
            .loggers(CallbackPhase::Success)
            .iter()
            .all(|logger| logger.callback_name() != CALLBACK_NAME)
    );
    wiring.pipeline.stop().await;
}
