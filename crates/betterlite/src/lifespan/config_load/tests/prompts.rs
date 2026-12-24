#![allow(
    clippy::too_many_lines,
    reason = "the prompt callback scenarios drive the registry, the model attributes and the removal across lists in one flow"
)]

use std::sync::mpsc::sync_channel;
use std::sync::{Arc, RwLock};
use std::thread;

use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::registry::identity::Attribute;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_logging::registry::sink::CallbackSink;
use betterlite_models::prompt_contracts::PromptManagementClient;
use tokio::runtime::Builder;

use super::super::error::ConfigLoadError;
use super::super::prompts::load_prompts;
use crate::lifespan::router_boot::tests::support::config_from;

const PROMPTS_CONFIG: &str = "model_list: []\nprompts:\n  - prompt_id: greeting\n    litellm_params:\n      prompt_integration: dotprompt\n";

#[tokio::test]
async fn a_config_with_prompts_fills_the_registry_and_registers_the_callback() {
    let config = config_from(PROMPTS_CONFIG);
    let callbacks = Arc::new(RwLock::new(CallbackRegistry::new(30)));
    let loaded = load_prompts(&config, None, Arc::clone(&callbacks))
        .await
        .expect("the prompts load");
    let registry = loaded.registry.read().await;
    assert!(
        registry
            .in_memory_prompts
            .contains_key("greeting::development")
    );
    let client = registry
        .prompt_id_to_custom_prompt
        .get("greeting::development")
        .expect("the prompt client is stored")
        .clone();
    assert_eq!(client.prompt_id.as_deref(), Some("greeting"));
    assert!(client.prompt_template_model.is_none());
    drop(registry);
    let callback_registry = callbacks.read().unwrap();
    let identities = callback_registry.list_identities(CallbackList::Callbacks);
    assert_eq!(identities.len(), 1);
    assert_eq!(identities[0].class_name, "CustomPromptManagement");
    assert_eq!(
        identities[0]
            .attributes
            .get("prompt_id")
            .map(Attribute::text),
        Some("greeting".to_owned())
    );
    assert!(
        !identities[0]
            .attributes
            .contains_key("prompt_template_model")
    );
    drop(callback_registry);
}

#[tokio::test]
async fn the_returned_callbacks_manager_shares_the_callback_registry() {
    let config = config_from(PROMPTS_CONFIG);
    let callbacks = Arc::new(RwLock::new(CallbackRegistry::new(30)));
    let loaded = load_prompts(&config, None, Arc::clone(&callbacks))
        .await
        .expect("the prompts load");
    let client = loaded
        .registry
        .read()
        .await
        .prompt_id_to_custom_prompt
        .get("greeting::development")
        .expect("the prompt client is stored")
        .clone();
    let with_model = PromptManagementClient {
        prompt_id: Some("greeting".to_owned()),
        prompt_template: Vec::new(),
        prompt_template_model: Some("gpt-4o".to_owned()),
        prompt_optional_params: None,
        completed_messages: None,
    };
    let anonymous = PromptManagementClient {
        prompt_id: None,
        prompt_template: Vec::new(),
        prompt_template_model: None,
        prompt_optional_params: None,
        completed_messages: None,
    };
    let mut manager = loaded.callbacks.lock().await;
    manager.add_litellm_callback(&with_model);
    manager.add_litellm_callback(&with_model);
    manager.add_litellm_callback(&anonymous);
    drop(manager);
    let added_registry = callbacks.read().unwrap();
    assert_eq!(
        added_registry
            .list_identities(CallbackList::Callbacks)
            .len(),
        3
    );
    let modeled = added_registry
        .list_identities(CallbackList::Callbacks)
        .iter()
        .find(|identity| identity.attributes.contains_key("prompt_template_model"))
        .expect("the modeled client has an identity");
    assert_eq!(
        modeled
            .attributes
            .get("prompt_template_model")
            .map(Attribute::text),
        Some("gpt-4o".to_owned())
    );
    assert_eq!(
        modeled.attributes.get("prompt_id").map(Attribute::text),
        Some("greeting".to_owned())
    );
    assert!(
        added_registry
            .list_identities(CallbackList::Callbacks)
            .iter()
            .any(|identity| identity.attributes.is_empty())
    );
    drop(added_registry);
    let identity = callbacks
        .read()
        .unwrap()
        .list_identities(CallbackList::Callbacks)
        .first()
        .expect("the prompt identity is registered")
        .clone();
    let mut success_registry = callbacks.write().unwrap();
    let _first = success_registry.register(
        identity.clone(),
        CallbackSink::Tracing,
        CallbackList::Success,
    );
    let _second = success_registry.register(
        identity.clone(),
        CallbackSink::Tracing,
        CallbackList::Failure,
    );
    assert_eq!(
        success_registry
            .list_identities(CallbackList::Success)
            .len(),
        1
    );
    assert_eq!(
        success_registry
            .list_identities(CallbackList::Failure)
            .len(),
        1
    );
    drop(success_registry);
    let mut remover = loaded.callbacks.lock().await;
    remover.remove_callback_from_all_lists(&client);
    drop(remover);
    let final_registry = callbacks.read().unwrap();
    assert_eq!(
        final_registry
            .list_identities(CallbackList::Callbacks)
            .len(),
        2
    );
    assert!(
        final_registry
            .list_identities(CallbackList::Callbacks)
            .iter()
            .all(|entry| entry.key() != identity.key())
    );
    assert!(
        final_registry
            .list_identities(CallbackList::Success)
            .is_empty()
    );
    assert!(
        final_registry
            .list_identities(CallbackList::Failure)
            .is_empty()
    );
    drop(final_registry);
}

#[test]
fn a_held_read_guard_makes_the_prompt_callback_write_wait_and_register() {
    let config = config_from(PROMPTS_CONFIG);
    let callbacks = Arc::new(RwLock::new(CallbackRegistry::new(30)));
    let runtime = Builder::new_current_thread().enable_all().build().unwrap();
    let (held_sender, held) = sync_channel(1);
    let (release, released) = sync_channel(1);
    let loaded = thread::scope(|scope| {
        let reader = &callbacks;
        scope.spawn(move || {
            let guard = reader.read().unwrap();
            held_sender.send(()).unwrap();
            released.recv().unwrap();
            drop(guard);
        });
        held.recv().unwrap();
        release.send(()).unwrap();
        runtime.block_on(load_prompts(&config, None, Arc::clone(&callbacks)))
    })
    .unwrap();
    let prompts = runtime.block_on(loaded.registry.read());
    assert!(
        prompts
            .in_memory_prompts
            .contains_key("greeting::development")
    );
    drop(prompts);
    let registry = callbacks.read().unwrap();
    let identities = registry.list_identities(CallbackList::Callbacks);
    assert_eq!(identities.len(), 1);
    assert_eq!(identities[0].class_name, "CustomPromptManagement");
    drop(registry);
}

#[tokio::test]
async fn a_full_callback_registry_keeps_the_prompt_and_skips_the_callback() {
    let config = config_from(PROMPTS_CONFIG);
    let callbacks = Arc::new(RwLock::new(CallbackRegistry::new(0)));
    let loaded = load_prompts(&config, None, Arc::clone(&callbacks))
        .await
        .expect("the prompt still loads");
    assert!(
        loaded
            .registry
            .read()
            .await
            .in_memory_prompts
            .contains_key("greeting::development")
    );
    assert!(
        callbacks
            .read()
            .unwrap()
            .list_identities(CallbackList::Callbacks)
            .is_empty()
    );
}

#[tokio::test]
async fn a_config_without_prompts_returns_an_empty_registry() {
    let callbacks = Arc::new(RwLock::new(CallbackRegistry::new(30)));
    let config = config_from("model_list: []\n");
    let loaded = load_prompts(&config, None, Arc::clone(&callbacks))
        .await
        .expect("no prompts load");
    assert!(loaded.registry.read().await.in_memory_prompts.is_empty());
    assert!(
        callbacks
            .read()
            .unwrap()
            .list_identities(CallbackList::Callbacks)
            .is_empty()
    );
    let empty = config_from("model_list: []\nprompts: []\n");
    let empty_loaded = load_prompts(&empty, None, Arc::clone(&callbacks))
        .await
        .expect("an empty list loads");
    assert!(
        empty_loaded
            .registry
            .read()
            .await
            .prompt_id_to_custom_prompt
            .is_empty()
    );
    assert!(
        callbacks
            .read()
            .unwrap()
            .list_identities(CallbackList::Callbacks)
            .is_empty()
    );
}

#[tokio::test]
async fn an_unsupported_integration_stops_startup_with_the_prompt_error_text() {
    let config = config_from(
        "model_list: []\nprompts:\n  - prompt_id: greeting\n    litellm_params:\n      prompt_integration: langfuse\n",
    );
    let callbacks = Arc::new(RwLock::new(CallbackRegistry::new(30)));
    let error = load_prompts(&config, None, callbacks)
        .await
        .err()
        .expect("the unsupported prompt is refused");
    assert!(matches!(&error, ConfigLoadError::Prompts(_)));
    assert_eq!(
        error.to_string(),
        "prompt greeting could not be initialized: Unsupported prompt: langfuse"
    );
}

#[tokio::test]
async fn a_prompt_without_a_valid_specification_stops_startup() {
    let config = config_from(
        "model_list: []\nprompts:\n  - prompt_id: 5\n    litellm_params:\n      prompt_integration: dotprompt\n",
    );
    let callbacks = Arc::new(RwLock::new(CallbackRegistry::new(30)));
    let error = load_prompts(&config, None, callbacks)
        .await
        .err()
        .expect("the invalid prompt is refused");
    assert!(matches!(&error, ConfigLoadError::Prompts(_)));
    assert_eq!(
        error.to_string(),
        "prompt at index 0 is not a valid prompt specification"
    );
}
