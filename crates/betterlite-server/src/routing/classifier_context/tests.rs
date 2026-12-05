#![cfg(test)]

use std::sync::Arc;

use betterlite_config::sections::classifier_context as section;
use betterlite_config::sections::local_ttl_cache::Settings as CacheSettings;
use betterlite_context::local_ttl_cache::dual::{Diagnostics, DualLocalCache};
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::responses_input_messages::InputRequest;
use betterlite_openai::chat::Role;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_router::classifier_context::settings::ContextSettings;

use crate::routing::classifier_context::{
    anthropic_messages, deployment_context, responses_messages,
};

const fn configured() -> section::Config {
    section::Config {
        classifier_context_window_size: 5,
        classifier_context_budget_chars: 1200,
        classifier_context_per_turn_chars: Some(400),
        classifier_context_include_assistant_turns: true,
    }
}

#[test]
fn a_deployment_without_bounds_keeps_its_index() {
    let settings = section::Settings {
        deployments: vec![None, Some(configured())],
    };
    assert_eq!(deployment_context(&settings, 0), ContextSettings::default());
    assert_eq!(
        deployment_context(&settings, 1),
        ContextSettings {
            window_size: 5,
            budget_chars: 1200,
            per_turn_chars: Some(400),
            include_assistant_turns: true,
        }
    );
    assert_eq!(deployment_context(&settings, 2), ContextSettings::default());
}

#[tokio::test]
async fn messages_become_structured_chat_messages() {
    let body: JsonMap = serde_json::from_str(
        r#"{"model":"claude","max_tokens":16,"system":"be brief","messages":[{"role":"user","content":"hello"}]}"#,
    )
    .unwrap();
    let messages = anthropic_messages(&body).await.unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0].role, Role::System);
    assert_eq!(messages[1].role, Role::User);
}

#[tokio::test]
async fn a_body_without_messages_carries_no_context() {
    let body: JsonMap = serde_json::from_str(r#"{"model":"claude","max_tokens":16}"#).unwrap();
    assert!(anthropic_messages(&body).await.unwrap().is_empty());
}

fn cache() -> DualLocalCache {
    DualLocalCache::new(
        None,
        None,
        &CacheSettings::default(),
        Arc::new(|| 0.0_f64),
        Diagnostics {
            redactor: Arc::new(Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap()),
            emit: Arc::new(|_event| {}),
        },
    )
}

#[test]
fn responses_input_becomes_structured_chat_messages() {
    let request: InputRequest =
        serde_json::from_str(r#"{"instructions":"be brief","input":"hello"}"#).unwrap();
    let messages = responses_messages(&request, false, ApiLimits::default(), &cache()).unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0].role, Role::System);
    assert_eq!(messages[1].role, Role::User);
}
