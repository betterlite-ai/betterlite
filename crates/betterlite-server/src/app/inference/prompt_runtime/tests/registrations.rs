use std::fs;
use std::sync::Arc;
use std::time::Duration;

use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_logging::registry::identity::{Attribute, CallbackIdentity};
use betterlite_logging::registry::phases::CallbackList;
use betterlite_logging::registry::sink::CallbackSink;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::prompt_spec::PromptSpec;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_prompts::registry::prompt_registry::InMemoryPromptRegistry;
use chrono::{DateTime, Utc};
use futures_util::future::join;
use indexmap::IndexMap;
use tokio::net::TcpListener;
use tokio::time::timeout;

use super::{NO_PROMPTS, add_callback, configured, greeting, register, render, serve_prompt, spec};
use crate::app::inference::chat_stream::tests::logging_state;
use crate::app::inference::prompt_runtime::PromptRuntime;
use crate::guardrails::pre_call_hook::prompt::process_prompt_template;

#[tokio::test]
async fn registered_objects_keep_their_place_and_detect_the_backend_id() {
    let state = configured(NO_PROMPTS);
    let runtime = PromptRuntime::for_server(&state);
    let prompt = spec("outer", "dotprompt", "Custom", 1_i64);
    register(&state, &prompt).await;
    add_callback(&state, "anthropic_cache_control_hook");
    let identity = CallbackIdentity {
        class_name: "CustomPromptManagement".to_owned(),
        attributes: IndexMap::from([(
            "prompt_id".to_owned(),
            Attribute::Text("greeting".to_owned()),
        )]),
    };
    let _registered = state.shared.callbacks.write().unwrap().register(
        identity,
        CallbackSink::Tracing,
        CallbackList::Callbacks,
    );
    add_callback(&state, "dotprompt");
    let managers = runtime.configured().await.unwrap();
    let explicit = runtime
        .managers
        .manager_for(&prompt, &runtime.registry)
        .await
        .unwrap();
    assert_eq!(managers.len(), 3);
    assert_eq!(
        managers[0].integration_name(),
        "anthropic_cache_control_hook"
    );
    assert!(Arc::ptr_eq(&explicit, &managers[1]));
    assert!(!Arc::ptr_eq(&explicit, &managers[2]));
    let mut data: JsonMap = serde_json::from_str(r#"{"model":"gpt-4o","messages":[],"prompt_id":"greeting","prompt_variables":{"name":"Lin"}}"#).unwrap();
    let mut log = logging_state();
    runtime.prepare_chat(&mut log, &mut data).await.unwrap();
    assert!(
        serde_json::to_string(&data["messages"])
            .unwrap()
            .contains("Custom Lin")
    );
}

#[tokio::test]
async fn registered_inline_keeps_directory_versions() {
    let directory = tempfile::tempdir().unwrap();
    let state = configured(&format!(
        "litellm_settings:\n  global_prompt_directory: '{}'\n",
        directory.path().display()
    ));
    let runtime = PromptRuntime::for_server(&state);
    let prompt = greeting("Inline");
    register(&state, &prompt).await;
    fs::write(
        directory.path().join("greeting.v1.prompt"),
        "---\nmodel: gpt-4\n---\nUser: Versioned {{name}}",
    )
    .unwrap();
    let mut log = logging_state();
    let mut data: JsonMap = serde_json::from_str(r#"{"model":"gpt-4o","messages":[],"prompt_id":"greeting","prompt_version":1,"prompt_variables":{"name":"Lin"}}"#).unwrap();
    let call_type = HookCallType::Known(CallType::Acompletion);
    process_prompt_template(&mut data, &mut log, call_type, runtime.as_ref())
        .await
        .unwrap();
    assert!(
        serde_json::to_string(&data["messages"])
            .unwrap()
            .contains("Versioned Lin")
    );
    let base = render(runtime, &mut log, &prompt, "Ada").await.unwrap();
    assert!(base.contains("Inline Ada"));
}

#[tokio::test]
async fn metadata_only_patch_refetches_the_generic_template() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let state = configured(NO_PROMPTS);
    let runtime = PromptRuntime::for_server(&state);
    let mut prompt: PromptSpec = serde_json::from_str(&format!(r#"{{"prompt_id":"greeting","litellm_params":{{"prompt_id":"greeting","prompt_integration":"generic_prompt_management","api_base":"http://{address}","api_key":"repository","provider_specific_query_params":{{"team":"docs"}}}}}}"#)).unwrap();
    let mut log = logging_state();
    register(&state, &prompt).await;
    let first = render(runtime, &mut log, &prompt, "Ada");
    let ((), before) = timeout(
        Duration::from_secs(5),
        join(serve_prompt(&listener, &state, "Before"), first),
    )
    .await
    .unwrap();
    assert!(before.unwrap().contains("Before Ada"));
    prompt
        .prompt_info
        .extra
        .insert("owner".to_owned(), Json::Text("docs".to_owned()));
    register(&state, &prompt).await;
    let second = render(runtime, &mut log, &prompt, "Lin");
    let ((), after) = timeout(
        Duration::from_secs(5),
        join(serve_prompt(&listener, &state, "After"), second),
    )
    .await
    .unwrap();
    assert!(after.unwrap().contains("After Lin"));
}

#[tokio::test]
async fn a_recreated_row_drops_the_old_manager_but_keeps_its_snapshot() {
    let state = configured(NO_PROMPTS);
    let runtime = PromptRuntime::for_server(&state);
    let mut row = greeting("same");
    row.created_at = Some(Utc::now());
    register(&state, &row).await;
    let original = runtime
        .managers
        .manager_for(&row, &runtime.registry)
        .await
        .unwrap();
    *runtime.registry.write().await = InMemoryPromptRegistry::default();
    row.created_at = Some(DateTime::UNIX_EPOCH);
    register(&state, &row).await;
    let replacement = runtime
        .managers
        .manager_for(&row, &runtime.registry)
        .await
        .unwrap();
    assert!(!Arc::ptr_eq(&original, &replacement));
    let dynamic = Json::Object(JsonObject::new());
    assert!(
        original
            .should_run(Some("greeting"), None, &dynamic)
            .unwrap()
    );
}

#[tokio::test]
async fn directory_load_waits_for_a_permit_without_holding_the_registry() {
    use futures_util::FutureExt as _;
    let directory = tempfile::tempdir().unwrap();
    let state = configured(&format!(
        "litellm_settings:\n  global_prompt_directory: '{}'\n",
        directory.path().display()
    ));
    add_callback(&state, "dotprompt");
    let runtime = PromptRuntime::for_server(&state);
    let held = runtime.files.slots.acquire_many(2).await.unwrap();
    let mut log = logging_state();
    let mut data: JsonMap =
        serde_json::from_str(r#"{"model":"gpt-4o","messages":[],"prompt_id":"late"}"#).unwrap();
    let mut pending = Box::pin(runtime.prepare_chat(&mut log, &mut data));
    assert!(pending.as_mut().now_or_never().is_none());
    let writable = state.shared.prompts.try_write().unwrap();
    drop(writable);
    fs::write(directory.path().join("late.prompt"), "User: Just in time").unwrap();
    drop(held);
    pending.await.unwrap();
    let received = serde_json::to_string(&data["messages"]).unwrap();
    assert!(received.contains("Just in time"), "{received}");
}
