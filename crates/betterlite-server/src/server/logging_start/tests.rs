#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_logging::logging_streams::assembler::ChatStreamAssembler;
use betterlite_logging::logging_success::handler::SuccessHandler;
use betterlite_logging::registry::CallbackRegistry;

use super::start_logging;
use crate::routes::tests::state_for;

const CONFIG: &str = r#"
model_list:
  - {model_name: g, litellm_params: {model: openai/m, api_key: k}}
litellm_settings:
  turn_off_message_logging: true
  standard_logging_payload_excluded_fields: ["messages", "response"]
  log_client_error_tracebacks: true
"#;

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
    wiring.pipeline.stop().await;
}
