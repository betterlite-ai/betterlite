use std::sync::Arc;

use betterlite_logging::registry::phases::CallbackList;

use super::handoff_support::{HandoffSetup, PLAIN, start_handoff};

const PROMPT_CONFIG: &str = "general_settings:\n  master_key: sk-test\nprompts:\n  - prompt_id: greeting\n    litellm_params:\n      prompt_integration: dotprompt\n";

const VECTOR_CONFIG: &str = "general_settings:\n  master_key: sk-test\nvector_store_registry:\n  - vector_store_name: docs\n    litellm_params:\n      vector_store_id: vs-1\n      custom_llm_provider: openai\n";

#[tokio::test]
async fn handoff_prompts_reach_started() {
    let with_prompt = HandoffSetup {
        config: PROMPT_CONFIG,
        ..PLAIN
    };
    let handoff = start_handoff(with_prompt).await;
    let started = handoff.started();
    let prompts = started.prompts.read().await;
    assert!(
        prompts
            .in_memory_prompts
            .contains_key("greeting::development")
    );
    drop(prompts);
    let callbacks = started.callbacks.read().await;
    let listed = callbacks.list_identities(CallbackList::Callbacks);
    let manager = "CustomPromptManagement";
    assert!(listed.iter().any(|identity| identity.class_name == manager));
    drop(callbacks);
    handoff.stop().await;
}

#[tokio::test]
async fn handoff_vector_stores_are_one() {
    let with_store = HandoffSetup {
        config: VECTOR_CONFIG,
        ..PLAIN
    };
    let handoff = start_handoff(with_store).await;
    let started = handoff.started();
    let object_sync = &started.config_sync.object_sync.vector_stores;
    assert!(Arc::ptr_eq(&started.vector_stores, object_sync));
    let outputs = started.outputs();
    assert!(Arc::ptr_eq(&started.vector_stores, &outputs.vector_stores));
    drop(outputs);
    {
        let stores = started.vector_stores.stores.read().unwrap();
        let ids: Vec<Option<&str>> = stores
            .as_ref()
            .unwrap()
            .stores
            .iter()
            .map(|store| store.vector_store_id.as_deref())
            .collect();
        assert_eq!(ids, vec![Some("vs-1")]);
    }
    handoff.stop().await;
}
