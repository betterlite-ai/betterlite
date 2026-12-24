#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_logging::callback_logger::resolver::LoggerResolver;
use betterlite_logging::cold_storage_key::{ColdStorageLocator, ColdStorageTarget};
use betterlite_logging::logging_streams::assembler::ChatStreamAssembler;
use betterlite_logging::logging_success::ports::StandardPayloadBuilder;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::s3_transport::options::PartitionGranularity;
use betterlite_models::decisions::Json;
use chrono::DateTime;
use tokio::time::timeout;

use super::{start_logging, success_inputs};
use crate::api::anthropic_messages_routes::tests::support::logging_state;
use crate::routes::tests::state_for;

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
    assert!(wiring.success.privacy.turn_off_message_logging);
    assert!(!wiring.success.privacy.redact_user_api_key_info);
    let known = wiring.success.known_callback.as_ref();
    assert!(known("langfuse"));
    assert!(!known("my_custom_callback"));
    wiring.pipeline.stop().await;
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
