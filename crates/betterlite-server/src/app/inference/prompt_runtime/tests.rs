#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;
use betterlite_core::api::prompt_hook_dispatch::gate::should_run_prompt_hooks;
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::registry::catalog::CatalogInputs;
use betterlite_models::decisions::Json;
use betterlite_models::generic_prompt_api::request::{PromptApiRequest, PromptApiTransport as _};
use betterlite_models::model_registration::JsonObject;
use betterlite_models::prompt_contracts::{
    PromptIgnoreFlags, PromptManagementClient, PromptParams,
};
use betterlite_models::prompt_spec::PromptSpec;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_prompts::litellm_agent_resolver::LitellmAgentResolver;
use betterlite_prompts::orchestration::prompt_orchestration::ChatCompletionPromptRequest;
use betterlite_prompts::registry::mutation::prompt_registry_mutation::callback_build::build_prompt_callback;
use betterlite_prompts::registry::prompt_registry_helpers::registry_key_for_prompt;
use futures_util::future::join;
use http::header::{AUTHORIZATION, CONTENT_TYPE};
use indexmap::IndexMap;
use rstest::rstest;
use secrecy::SecretString;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use super::PromptRuntime;
use super::error::PromptRuntimeError;
use super::managers::SpecManagers;
use super::transport::{GenericPromptTransport, outbound};
use crate::app::callbacks::catalog::prompt_factory::PromptLoggerFactory;
use crate::app::inference::chat_stream::tests::logging_state;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::pre_call_hook::prompt::{
    PromptCompile, PromptTemplates as _, process_prompt_template,
};
use crate::routes::tests::state_for;
use crate::state::ServerState;

const NO_PROMPTS: &str = "model_list: []\n";

fn factory_for(source: &str) -> PromptLoggerFactory {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)
    .unwrap();
    let state = state_for(&config);
    let catalog_inputs = CatalogInputs {
        config: Arc::new(config.clone()),
        http: state.shared.http.clone(),
        env: Arc::new(BTreeMap::<String, String>::new()),
        callback_settings: BTreeMap::new(),
        tracker: state.shared.http.tracker.clone(),
        shutdown: CancellationToken::new(),
        aws: Arc::new(state.shared.aws_credentials.clone()),
    };
    PromptLoggerFactory::new(
        &config,
        &state.shared,
        Arc::new(LitellmAgentResolver),
        catalog_inputs,
    )
}

fn greeting_request<'request>(
    dynamic: &'request Json,
    variables: &'request PromptParams,
) -> ChatCompletionPromptRequest<'request> {
    ChatCompletionPromptRequest {
        model: "gpt-4o",
        messages: serde_json::from_str(r#"[{"role": "user", "content": "and you?"}]"#).unwrap(),
        non_default_params: IndexMap::new(),
        prompt_id: Some("greeting"),
        prompt_variables: Some(variables),
        dynamic_callback_params: dynamic,
        prompt_spec: None,
        prompt_label: None,
        prompt_version: None,
        ignore_flags: PromptIgnoreFlags {
            model: false,
            optional_params: false,
        },
    }
}

// the file is written after the manager exists, so only a lazy read of the configured directory finds it
#[tokio::test]
async fn directory_reaches_factory() {
    let directory = tempfile::tempdir().unwrap();
    let source = format!(
        "litellm_settings:\n  callbacks: [dotprompt]\n  global_prompt_directory: '{}'\n",
        directory.path().display()
    );
    let factory = factory_for(&source);
    let managers = factory.configured(&["dotprompt".to_owned()]);
    let [manager] = managers.as_slice() else {
        panic!("dotprompt builds one manager");
    };
    fs::write(
        directory.path().join("greeting.prompt"),
        "---\nmodel: gpt-4\n---\nHi {{ name }}",
    )
    .unwrap();
    let dynamic = Json::Object(IndexMap::new());
    assert!(
        manager
            .should_run(Some("greeting"), None, &dynamic)
            .unwrap()
    );
    let variables: PromptParams = serde_json::from_str(r#"{"name": "Ada"}"#).unwrap();
    let compiled = manager
        .async_completion_prompt(greeting_request(&dynamic, &variables))
        .await
        .unwrap();
    let rendered = serde_json::to_string(&compiled.messages).unwrap();
    assert!(rendered.contains("Hi Ada"), "{rendered}");
    assert!(rendered.contains("and you?"), "{rendered}");
}

#[tokio::test]
async fn an_unset_directory_reads_no_files() {
    let factory = factory_for("litellm_settings:\n  callbacks: [dotprompt]\n");
    let managers = factory.configured(&["dotprompt".to_owned()]);
    let [manager] = managers.as_slice() else {
        panic!("dotprompt builds one manager");
    };
    let dynamic = Json::Object(IndexMap::new());
    assert!(
        !manager
            .should_run(Some("greeting"), None, &dynamic)
            .unwrap()
    );
}

fn configured(source: &str) -> Arc<ServerState> {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)
    .unwrap();
    state_for(&config)
}

fn runtime_for(state: &ServerState) -> PromptRuntime {
    PromptRuntime {
        factory: Arc::clone(&state.callback_loggers.prompt_factory),
        callbacks: state.config.sections.callback_settings.callbacks.clone(),
        registry: Arc::clone(&state.shared.prompts),
        vector_stores: Arc::clone(&state.shared.vector_stores),
        managers: SpecManagers {
            http: state.shared.http.clone(),
            built: Mutex::new(BTreeMap::new()),
        },
    }
}

fn spec(prompt_id: &str, integration: &str, word: &str, version: i64) -> PromptSpec {
    let source = format!(
        r#"{{"prompt_id": "{prompt_id}", "litellm_params": {{"prompt_id": "greeting", "prompt_integration": "{integration}", "dotprompt_content": "---\nmodel: gpt-4\n---\nUser: {word} {{{{ name }}}}"}}, "version": {version}}}"#
    );
    serde_json::from_str(&source).unwrap()
}

fn greeting(word: &str) -> PromptSpec {
    spec("greeting", "dotprompt", word, 1_i64)
}

async fn register(state: &ServerState, prompt: &PromptSpec) {
    let (registered, callback) = build_prompt_callback(prompt).unwrap();
    let key = registry_key_for_prompt(&registered);
    let mut registry = state.shared.prompts.write().await;
    registry
        .prompt_id_to_custom_prompt
        .insert(key.clone(), callback);
    registry.in_memory_prompts.insert(key, registered);
}

async fn render(
    runtime: &PromptRuntime,
    logging: &mut LoggingState,
    prompt: &PromptSpec,
    name: &str,
) -> Result<String, ProxyHookError> {
    let variables: JsonObject = serde_json::from_str(&format!(r#"{{"name": "{name}"}}"#)).unwrap();
    let messages: Vec<Json> =
        serde_json::from_str(r#"[{"role": "user", "content": "and you?"}]"#).unwrap();
    let callback = PromptManagementClient {
        prompt_id: Some("greeting".to_owned()),
        prompt_template: Vec::new(),
        prompt_template_model: None,
        prompt_optional_params: None,
        completed_messages: None,
    };
    let mut request_kwargs = JsonObject::new();
    let compiled = runtime
        .compile(PromptCompile {
            logging,
            spec: prompt,
            callback: &callback,
            prompt_id: Some("greeting"),
            model: "gpt-4o",
            messages,
            non_default_params: JsonObject::new(),
            prompt_variables: Some(&variables),
            prompt_label: None,
            prompt_version: None,
            request_kwargs: &mut request_kwargs,
        })
        .await?;
    assert_eq!(compiled.model, "gpt-4");
    Ok(serde_json::to_string(&compiled.messages).unwrap())
}

#[rstest]
#[case("[anthropic_cache_control_hook, dotprompt]", ["anthropic_cache_control_hook", "dotprompt"])]
#[case("[dotprompt, anthropic_cache_control_hook]", ["dotprompt", "anthropic_cache_control_hook"])]
#[tokio::test]
async fn callbacks_keep_their_configured_order(
    #[case] callbacks: &str,
    #[case] expected: [&str; 2],
) {
    let state = configured(&format!("litellm_settings:\n  callbacks: {callbacks}\n"));
    let runtime = runtime_for(&state);
    let managers = runtime.factory.configured(&runtime.callbacks);
    let names: Vec<&str> = managers
        .iter()
        .map(|manager| manager.integration_name())
        .collect();
    assert_eq!(names, expected);
    let again = runtime.factory.configured(&runtime.callbacks);
    assert!(Arc::ptr_eq(&managers[0], &again[0]));
}

#[tokio::test]
async fn registry_replacement_is_visible_at_once() {
    let state = configured(NO_PROMPTS);
    let runtime = runtime_for(&state);
    let mut logging = logging_state();
    let lookup = || runtime.resolve_prompt_spec("greeting", None, Some("development"));
    assert!(lookup().is_none());
    register(&state, &greeting("Hi")).await;
    let first = lookup().unwrap();
    assert!(runtime.prompt_callback(&first).is_some());
    let rendered = render(&runtime, &mut logging, &first, "Ada").await.unwrap();
    assert!(rendered.contains("Hi Ada"), "{rendered}");
    register(&state, &greeting("Hello")).await;
    let replaced = lookup().unwrap();
    let edited = render(&runtime, &mut logging, &replaced, "Ada")
        .await
        .unwrap();
    assert!(edited.contains("Hello Ada"), "{edited}");
    state.shared.prompts.write().await.in_memory_prompts.clear();
    assert!(lookup().is_none());
}

// the write guard stays held for the whole compile, so any registry await inside it would time out
#[tokio::test]
async fn a_compile_holds_no_registry_lock() {
    let state = configured(NO_PROMPTS);
    let runtime = runtime_for(&state);
    let prompt = greeting("Hi");
    register(&state, &prompt).await;
    let writer = state.shared.prompts.write().await;
    let lookup = runtime.resolve_prompt_spec("greeting", None, Some("development"));
    assert!(lookup.is_none());
    assert!(runtime.prompt_callback(&prompt).is_none());
    let mut logging = logging_state();
    let pending = render(&runtime, &mut logging, &prompt, "Ada");
    let rendered = timeout(Duration::from_secs(5_u64), pending)
        .await
        .unwrap()
        .unwrap();
    drop(writer);
    assert!(rendered.contains("Hi Ada"), "{rendered}");
}

#[tokio::test]
async fn one_manager_serves_a_spec_until_it_changes() {
    let state = configured(NO_PROMPTS);
    let runtime = runtime_for(&state);
    let (managers, registry) = (&runtime.managers, &runtime.registry);
    let original = greeting("Hi");
    register(&state, &original).await;
    let first = managers.manager_for(&original, registry).await.unwrap();
    let again = managers.manager_for(&original, registry).await.unwrap();
    assert!(Arc::ptr_eq(&first, &again));
    let edited = greeting("Hello");
    register(&state, &edited).await;
    let rebuilt = managers.manager_for(&edited, registry).await.unwrap();
    assert!(!Arc::ptr_eq(&first, &rebuilt));
    let later = spec("greeting.v2", "dotprompt", "Hi", 2_i64);
    register(&state, &later).await;
    let other = managers.manager_for(&later, registry).await.unwrap();
    assert!(!Arc::ptr_eq(&rebuilt, &other));
    let kept = managers.manager_for(&edited, registry).await.unwrap();
    assert!(Arc::ptr_eq(&rebuilt, &kept));
    state.shared.prompts.write().await.in_memory_prompts.clear();
    let unregistered = spec("greeting.v3", "dotprompt", "Hi", 3_i64);
    managers.manager_for(&unregistered, registry).await.unwrap();
    assert_eq!(managers.built.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn concurrent_calls_keep_their_own_state() {
    let state = configured(NO_PROMPTS);
    let runtime = runtime_for(&state);
    let prompt = greeting("Hi");
    let (mut ada_state, mut grace_state) = (logging_state(), logging_state());
    let both = join(
        render(&runtime, &mut ada_state, &prompt, "Ada"),
        render(&runtime, &mut grace_state, &prompt, "Grace"),
    );
    let (ada, grace) = both.await;
    assert!(ada.unwrap().contains("Hi Ada"));
    assert!(grace.unwrap().contains("Hi Grace"));
    let ada_logged = serde_json::to_string(&ada_state.messages).unwrap();
    let grace_logged = serde_json::to_string(&grace_state.messages).unwrap();
    assert!(ada_logged.contains("Hi Ada"), "{ada_logged}");
    assert!(!ada_logged.contains("Grace"), "{ada_logged}");
    assert!(grace_logged.contains("Hi Grace"), "{grace_logged}");
    assert!(!grace_logged.contains("Ada"), "{grace_logged}");
}

#[tokio::test]
async fn an_unknown_integration_fails_the_compile() {
    let state = configured(NO_PROMPTS);
    let runtime = runtime_for(&state);
    let prompt = spec("greeting", "langfuse", "Hi", 1_i64);
    let built = runtime
        .managers
        .manager_for(&prompt, &runtime.registry)
        .await;
    let Err(PromptRuntimeError::UnknownIntegration(name)) = built else {
        panic!("langfuse registers no prompt initializer");
    };
    assert_eq!(name, "langfuse");
    let mut logging = logging_state();
    let Err(ProxyHookError::Other(message)) = render(&runtime, &mut logging, &prompt, "Ada").await
    else {
        panic!("an unknown integration has no manager");
    };
    assert!(message.contains("langfuse"), "{message}");
}

// the proxy consumes a registered prompt, so the SDK hook later sees no prompt key to run on
#[tokio::test]
async fn the_pre_call_consumes_a_registry_prompt_once() {
    let state = configured(NO_PROMPTS);
    let runtime = runtime_for(&state);
    register(&state, &greeting("Hi")).await;
    let mut data: JsonMap = serde_json::from_str(
        r#"{"model": "gpt-4o", "messages": [{"role": "user", "content": "and you?"}], "prompt_id": "greeting", "prompt_variables": {"name": "Ada"}}"#,
    )
    .unwrap();
    let mut logging = logging_state();
    let call_type = HookCallType::Known(CallType::Acompletion);
    process_prompt_template(&mut data, &mut logging, call_type, &runtime)
        .await
        .unwrap();
    assert_eq!(data["model"], "gpt-4");
    for consumed in ["prompt_id", "prompt_variables", "prompt_environment"] {
        assert!(!data.contains_key(consumed), "{consumed}");
    }
    let rendered = serde_json::to_string(&data["messages"]).unwrap();
    assert!(
        rendered.contains("Hi Ada") && rendered.contains("and you?"),
        "{rendered}"
    );
    let remaining: JsonObject =
        serde_json::from_str(&serde_json::to_string(&data).unwrap()).unwrap();
    assert!(!should_run_prompt_hooks(&remaining, None, None, None));
}

// a prompt only a configured callback knows keeps its id for the SDK hook
#[tokio::test]
async fn an_unregistered_prompt_keeps_its_keys() {
    let state = configured(NO_PROMPTS);
    let runtime = runtime_for(&state);
    let mut data: JsonMap =
        serde_json::from_str(r#"{"model": "gpt-4o", "messages": [], "prompt_id": "elsewhere"}"#)
            .unwrap();
    let mut logging = logging_state();
    let call_type = HookCallType::Known(CallType::Acompletion);
    process_prompt_template(&mut data, &mut logging, call_type, &runtime)
        .await
        .unwrap();
    assert_eq!(data["prompt_id"], "elsewhere");
    assert_eq!(data["model"], "gpt-4o");
}

#[tokio::test]
async fn the_generic_fetch_keeps_its_headers_secret() {
    let request = PromptApiRequest {
        url: "https://prompts.example/beta/litellm_prompt_management".to_owned(),
        query: vec![("prompt_id".to_owned(), "greeting".to_owned())],
        headers: vec![
            ("Content-Type", SecretString::from("application/json")),
            ("Authorization", SecretString::from("Bearer sk-prompt")),
        ],
        timeout: Duration::from_secs(30_u64),
    };
    let built = outbound(&request).unwrap();
    assert_eq!(built.url.as_str(), request.url);
    assert_eq!(built.query, request.query);
    assert_eq!(built.deadline, Duration::from_secs(30_u64));
    assert_eq!(built.headers[CONTENT_TYPE], "application/json");
    let authorization = &built.headers[AUTHORIZATION];
    assert!(authorization.is_sensitive());
    assert_eq!(authorization, "Bearer sk-prompt");
    let state = configured(NO_PROMPTS);
    let transport = GenericPromptTransport {
        client: state.shared.http.clone(),
    };
    let blocking = transport.get(&request).unwrap_err();
    assert_eq!(blocking.kind(), io::ErrorKind::Unsupported);
}
