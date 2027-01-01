use std::fs;
use std::sync::Arc;
use std::time::Duration;

use crate::app::admin::prompts::mount_prompts;
use crate::routes::tests::state_for;
use crate::state::ServerState;
use crate::state::auth_key_lookup::tests::{config, database};
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use axum::{Extension, Router};
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_prompts::registry::mutation::prompt_registry_mutation::methods::PromptRegistryMutation as _;
use betterlite_prompts::registry::prompt_registry::RegistryPromptCallbacks;
use betterlite_prompts::registry::prompt_registry_helpers::registry_key_for_prompt;
use betterlite_server_base::auth_context::testing::master_caller;
use futures_util::future::join;
use tokio::net::TcpListener;
use tokio::time::timeout;
use tower::ServiceExt as _;

use super::{
    NO_PROMPTS, add_callback, configured, greeting, register, registration, render, serve_prompt,
    spec,
};
use crate::app::inference::chat_stream::tests::logging_state;
use crate::app::inference::prompt_runtime::PromptRuntime;
use crate::guardrails::pre_call_hook::prompt::process_prompt_template;

#[tokio::test]
async fn registered_objects_keep_their_place_and_detect_the_backend_id() {
    let state = configured(NO_PROMPTS);
    let runtime = PromptRuntime::for_server(&state);
    let prompt = spec("outer", "dotprompt", "Custom", 1_i64);
    add_callback(&state, "anthropic_cache_control_hook");
    register(&state, &prompt).await;
    add_callback(&state, "dotprompt");
    let managers = runtime.configured().await.unwrap();
    let explicit = runtime
        .managers
        .manager_for(&prompt, &registration(runtime, &prompt).await)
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

async fn write_prompt(app: &Router, method: Method, path: &str, body: String) {
    let request = Request::builder()
        .uri(path)
        .method(method)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

async fn fetch_greeting(state: &ServerState, listener: &TcpListener, expected: &str) {
    let runtime = PromptRuntime::for_server(state);
    let mut log = logging_state();
    let mut data: JsonMap = serde_json::from_str(r#"{"model":"gpt-4o","messages":[],"prompt_id":"greeting","prompt_variables":{"name":"Lin"}}"#).unwrap();
    let call_type = HookCallType::Known(CallType::Acompletion);
    let prepare = process_prompt_template(&mut data, &mut log, call_type, runtime.as_ref());
    let backend = serve_prompt(listener, state, expected);
    let ((), result) = timeout(Duration::from_secs(5), join(backend, prepare))
        .await
        .unwrap();
    result.unwrap();
    let messages = serde_json::to_string(&data["messages"]).unwrap();
    assert!(messages.contains(&format!("{expected} Lin")), "{messages}");
}

#[tokio::test]
async fn metadata_only_patch_refetches_the_generic_template() {
    let fixture = database().await;
    let state = state_for(&config(Some(&fixture.options.url)));
    let app = mount_prompts(Router::new(), &state).layer(Extension(master_caller()));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let body = format!(
        r#"{{"prompt_id":"greeting","litellm_params":{{"prompt_id":"greeting","prompt_integration":"generic_prompt_management","api_base":"http://{address}","api_key":"repository","provider_specific_query_params":{{"team":"docs"}}}}}}"#
    );
    let path = "/prompts/greeting";
    write_prompt(&app, Method::POST, "/prompts", body.clone()).await;
    fetch_greeting(&state, &listener, "Before").await;
    let patch = r#"{"prompt_info":{"prompt_type":"db","owner":"docs"}}"#;
    write_prompt(&app, Method::PATCH, path, patch.to_owned()).await;
    fetch_greeting(&state, &listener, "After").await;
    write_prompt(&app, Method::DELETE, path, String::new()).await;
    write_prompt(&app, Method::POST, "/prompts", body).await;
    fetch_greeting(&state, &listener, "Recreated").await;
    drop(app);
    drop(state);
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn a_recreated_row_drops_the_old_manager_but_keeps_its_snapshot() {
    let state = configured(NO_PROMPTS);
    let runtime = PromptRuntime::for_server(&state);
    let row = greeting("same");
    register(&state, &row).await;
    let original = runtime
        .managers
        .manager_for(&row, &registration(runtime, &row).await)
        .await
        .unwrap();
    let key = registry_key_for_prompt(&row);
    let mut callbacks = RegistryPromptCallbacks {
        registry: Arc::clone(&state.shared.callbacks),
    };
    runtime
        .registry
        .write()
        .await
        .remove_prompt(&key, &mut callbacks);
    assert!(
        !runtime
            .registry
            .read()
            .await
            .registrations
            .contains_key(&key)
    );
    assert!(runtime.configured().await.unwrap().is_empty());
    register(&state, &row).await;
    let replacement = runtime
        .managers
        .manager_for(&row, &registration(runtime, &row).await)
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

#[tokio::test]
async fn sdk_maps_the_typed_compile_failure() {
    use crate::app::inference::completion_target::Client;
    use betterlite_core::api::responses_provider_selection::prompting::PromptRuntimeError;
    use betterlite_sdk::completion_call::error::{CompletionCallError, into_call_error};
    use betterlite_sdk::completion_request::error::CompletionRequestError;
    use betterlite_sdk::completion_request::ports::{PromptManagement as _, PromptRequest};
    let state = configured(NO_PROMPTS);
    let mut prompt = greeting("Private");
    prompt.litellm_params.dotprompt_content =
        Some("---\ninput:\n  schema:\n    age: integer\n---\nUser: {{age}}".to_owned());
    register(&state, &prompt).await;
    let client = Client::from_server(&state).unwrap();
    let (_, _, port) = client.bridge();
    let request = PromptRequest {
        model: "openai/gpt-4".to_owned(),
        messages: Vec::new(),
        non_default_params: JsonObject::new(),
        prompt_id: Some("greeting".to_owned()),
        prompt_variables: Some(JsonObject::from([("age".to_owned(), Json::Bool(false))])),
        prompt_version: None,
        prompt_label: None,
    };
    let error = port.async_completion_prompt(request).await.unwrap_err();
    assert!(matches!(
        error.source.as_deref(),
        Some(PromptRuntimeError::Compile(_))
    ));
    assert_eq!(error.status_code, 400);
    let failure = CompletionCallError::Request(CompletionRequestError::PromptHook(error));
    let mapped = into_call_error(&failure, "gpt-4", "openai", &state.redactor);
    assert_eq!(mapped.class.metadata().status_code, 400);
    assert!(!mapped.to_string().contains("greeting"));
}

#[test]
fn proxy_maps_a_redacted_initialization_error() {
    use crate::guardrails::callback_caps::errors::ProxyHookError;
    use betterlite_core::api::responses_provider_selection::prompting::{
        PromptManagerError, PromptRuntimeError,
    };
    let init = PromptRuntimeError::UnknownIntegration("private".to_owned());
    let proxy = ProxyHookError::from(PromptManagerError::from(init));
    assert!(matches!(
        proxy,
        ProxyHookError::Provider { status: 500, .. }
    ));
    assert!(!proxy.to_string().contains("private"));
}
