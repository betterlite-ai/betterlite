#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::sync::Arc;
use std::time::{Duration, Instant};

use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_core::api::prompt_hook_dispatch::gate::should_run_prompt_hooks;
use betterlite_core::api::responses_create_call::deps::AsyncPromptPort;
use betterlite_core::api::responses_parameters::prompt_merge::{
    input_to_chat_messages, merge_prompt_management_input,
};
use betterlite_core::api::responses_provider_selection::prompting::{
    HookRequest, MergeAnswer, MergeRequest, PromptManager, PromptManagerError,
};
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_logging::logging_pre_post::env::{
    DebugSettings, GlobalFlags, PrePostEnv, TracingSink,
};
use betterlite_logging::logging_privacy::request::Decision;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_logging::registry::sink::CallbackSink;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_models::generic_prompt_api::request::PromptApiRequest;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::prompt_spec::PromptSpec;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_prompts::registry::mutation::prompt_registry_mutation::methods::PromptRegistryMutation as _;
use betterlite_prompts::registry::prompt_registry::{Registration, RegistryPromptCallbacks};
use betterlite_prompts::registry::prompt_registry_helpers::registry_key_for_prompt;
use betterlite_sdk::completion_request::ports::{PromptManagement as _, PromptRequest};
use betterlite_server_ops::policy_catalog_routes::sdk::ports::Runtime;
use chrono::Utc;
use futures_util::FutureExt as _;
use futures_util::future::join;
use http::Request;
use http::header::{AUTHORIZATION, CONTENT_TYPE};
use indexmap::IndexMap;
use rstest::rstest;
use secrecy::SecretString;
use tokio::net::TcpListener;
use tokio::time::timeout;

use super::PromptRuntime;
use super::chat::prepare_chat;
use super::responses::Responses;
use super::transport::outbound;
use crate::app;
use crate::app::inference::chat_stream::tests::logging_state;
use crate::app::inference::completion_target::Client;
use crate::app::inference::own_call_logging::OwnCallLogging;
use crate::app::inference::pre_call::pre_call_step;
use crate::app::inference::tests::booted_proxy::{
    ANSWER, CONFIG, HELLO, answering, boot, chat, key, provider_calls, stop,
};
use crate::app::tests::started_state;
use crate::guardrails::pre_call_hook::prompt::{
    PromptCompile, PromptTemplates as _, process_prompt_template,
};
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::PreCallInput;
use crate::routes::tests::state_for;
use crate::state::ServerState;
use crate::state::logging_wiring;
use betterlite_core::api::responses_create_call::deps::prompt_status;
use betterlite_core::api::responses_provider_selection::prompting::PromptRuntimeError;

const NO_PROMPTS: &str = "model_list: []\n";

async fn first_request(state: &Arc<ServerState>) -> JsonMap {
    let caller = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
    let (request, ()) = Request::post("/v1/chat/completions")
        .body(())
        .unwrap()
        .into_parts();
    let data = serde_json::from_str(r#"{"model":"gpt-4o","messages":[{"role":"user","content":"hi"}],"prompt_id":"greeting","prompt_variables":{"name":"Ada"}}"#).unwrap();
    let output = pre_call_step(state)
        .pre_call(PreCallInput {
            data,
            request: &request,
            key: &caller,
            route_type: RouteType::Completion,
            version: None,
            model: None,
            skip_guardrails: false,
        })
        .await
        .unwrap();
    let messages = serde_json::to_string(&output.logging.messages).unwrap();
    assert!(messages.contains("Hi Ada"), "{messages}");
    output.data
}

#[tokio::test]
async fn startup_installs_registry_before_the_first_request() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("litellm_settings: {callbacks: [dotprompt]}\n")
    .unwrap();
    let state = started_state(&config).await;
    app::start(&state).await.unwrap();
    let runtime = state
        .callback_loggers
        .prompts
        .lock()
        .unwrap()
        .clone()
        .unwrap();
    assert_eq!(
        runtime.configured().await.unwrap().managers[0].integration_name(),
        "dotprompt"
    );
    register(&state, &greeting("Hi")).await;
    // A management write in flight must delay lookup, never bypass it.
    let writer = state.shared.prompts.write().await;
    let mut pending = Box::pin(first_request(&state));
    assert!(pending.as_mut().now_or_never().is_none());
    drop(writer);
    let data = pending.await;
    assert_eq!(data["model"], "gpt-4");
    assert!(!data.contains_key("prompt_id"));
    logging_wiring::Slot::wiring(&state)
        .unwrap()
        .pipeline
        .stop()
        .await;
}

fn add_callback(state: &ServerState, name: &str) {
    let mut callbacks = state.shared.callbacks.write().unwrap();
    let identity = CallbackIdentity {
        class_name: name.to_owned(),
        attributes: IndexMap::new(),
    };
    let _registered = callbacks.register(identity, CallbackSink::Tracing, CallbackList::Callbacks);
}

// the file is written after the manager exists, so only a lazy read of the configured directory finds it
#[tokio::test]
async fn directory_reaches_factory() {
    let directory = tempfile::tempdir().unwrap();
    let source = format!(
        "litellm_settings:\n  callbacks: [dotprompt]\n  global_prompt_directory: '{}'\n",
        directory.path().display()
    );
    let state = configured(&source);
    let runtime = &PromptRuntime::for_server(&state);
    add_callback(&state, "dotprompt");
    let managers = runtime.configured().await.unwrap().managers;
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
    let mut logging = logging_state();
    let mut data: JsonMap = serde_json::from_str(r#"{"model":"gpt-4o","messages":[{"role":"user","content":"and you?"}],"prompt_id":"greeting","prompt_variables":{"name":"Ada"},"tools":[]}"#).unwrap();
    prepare_chat(runtime, &mut logging, &mut data)
        .await
        .unwrap();
    assert_eq!(data["model"], "gpt-4");
    assert!(!data.contains_key("tools"));
    let rendered = serde_json::to_string(&data["messages"]).unwrap();
    assert!(rendered.contains("Hi Ada"), "{rendered}");
    assert!(rendered.contains("and you?"), "{rendered}");
    assert_eq!(
        logging.model_call_details["prompt_integration"],
        Json::Text("dotprompt".to_owned())
    );
    assert!(!data.contains_key("prompt_id"));
}

#[tokio::test]
async fn an_unset_directory_reads_no_files() {
    let state = configured("litellm_settings:\n  callbacks: [dotprompt]\n");
    add_callback(&state, "dotprompt");
    let managers = PromptRuntime::for_server(&state)
        .configured()
        .await
        .unwrap()
        .managers;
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
    let mut callbacks = RegistryPromptCallbacks {
        registry: Arc::clone(&state.shared.callbacks),
    };
    let mut registry = state.shared.prompts.write().await;
    registry.callbacks = Arc::downgrade(&state.shared.callbacks);
    registry.reload_prompt(prompt, &mut callbacks).unwrap();
}

async fn registration(runtime: &PromptRuntime, prompt: &PromptSpec) -> Registration {
    let key = registry_key_for_prompt(prompt);
    runtime
        .registry
        .read()
        .await
        .registrations
        .get(&key)
        .cloned()
        .unwrap_or_default()
}

async fn render(
    runtime: &PromptRuntime,
    logging: &mut LoggingState,
    prompt: &PromptSpec,
    name: &str,
) -> Result<String, PromptManagerError> {
    let slot = registration(runtime, prompt).await;
    render_snapshot(runtime, logging, prompt, name, &slot).await
}

async fn render_snapshot(
    runtime: &PromptRuntime,
    logging: &mut LoggingState,
    prompt: &PromptSpec,
    name: &str,
    slot: &Registration,
) -> Result<String, PromptManagerError> {
    let variables: JsonObject = serde_json::from_str(&format!(r#"{{"name": "{name}"}}"#)).unwrap();
    let messages: Vec<Json> =
        serde_json::from_str(r#"[{"role": "user", "content": "and you?"}]"#).unwrap();
    let mut request_kwargs = JsonObject::new();
    let compiled = runtime
        .compile(PromptCompile {
            logging,
            spec: prompt,
            registration: slot,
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
#[case::cache_first("[anthropic_cache_control_hook, dotprompt]", ["anthropic_cache_control_hook", "dotprompt"])]
#[case::directory_first("[dotprompt, anthropic_cache_control_hook]", ["dotprompt", "anthropic_cache_control_hook"])]
#[tokio::test]
async fn callbacks_keep_their_configured_order(
    #[case] callbacks: &str,
    #[case] expected: [&str; 2],
) {
    let state = configured(&format!("litellm_settings:\n  callbacks: {callbacks}\n"));
    let runtime = &PromptRuntime::for_server(&state);
    add_callback(&state, expected[0]);
    add_callback(&state, "unrelated");
    add_callback(&state, expected[1]);
    let managers = runtime.configured().await.unwrap().managers;
    let names: Vec<&str> = managers
        .iter()
        .map(|manager| manager.integration_name())
        .collect();
    assert_eq!(names, expected);
    let removed = state
        .shared
        .callbacks
        .write()
        .unwrap()
        .remove_class_from_list(expected[0], CallbackList::Callbacks);
    assert_eq!(removed, 1);
    let again = runtime.configured().await.unwrap().managers;
    assert_eq!(again.len(), 1);
    assert!(Arc::ptr_eq(&managers[1], &again[0]));
}

#[tokio::test]
async fn registry_replacement_is_visible_at_once() {
    let state = configured(NO_PROMPTS);
    let runtime = &PromptRuntime::for_server(&state);
    let mut logging = logging_state();
    let lookup = || runtime.resolve_prompt("greeting", None, Some("development"));
    assert!(lookup().await.is_none());
    register(&state, &greeting("Hi")).await;
    let first = lookup().await.unwrap();
    assert!(first.registration.is_some());
    let rendered = render(runtime, &mut logging, &first.spec, "Ada")
        .await
        .unwrap();
    assert!(rendered.contains("Hi Ada"), "{rendered}");
    register(&state, &greeting("Hello")).await;
    let replaced = lookup().await.unwrap();
    let edited = render(runtime, &mut logging, &replaced.spec, "Ada")
        .await
        .unwrap();
    assert!(edited.contains("Hello Ada"), "{edited}");
    state.shared.prompts.write().await.in_memory_prompts.clear();
    assert!(lookup().await.is_none());
}

// the write guard stays held for the whole compile, so any registry await inside it would time out
#[tokio::test]
async fn a_compile_holds_no_registry_lock() {
    let state = configured(NO_PROMPTS);
    let runtime = &PromptRuntime::for_server(&state);
    let prompt = greeting("Hi");
    register(&state, &prompt).await;
    let slot = registration(runtime, &prompt).await;
    let writer = state.shared.prompts.write().await;
    let lookup = runtime.resolve_prompt("greeting", None, Some("development"));
    assert!(lookup.now_or_never().is_none());
    let mut logging = logging_state();
    let pending = render_snapshot(runtime, &mut logging, &prompt, "Ada", &slot);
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
    let runtime = &PromptRuntime::for_server(&state);
    let managers = &runtime.managers;
    let original = greeting("Hi");
    register(&state, &original).await;
    let slot = registration(runtime, &original).await;
    let (left, right) = join(
        managers.manager_for(&original, &slot),
        managers.manager_for(&original, &slot),
    )
    .await;
    let first = left.unwrap();
    assert!(Arc::ptr_eq(&first, &right.unwrap()));
    register(&state, &original).await;
    let new_slot = registration(runtime, &original).await;
    let rebuilt = managers.manager_for(&original, &new_slot).await.unwrap();
    assert!(!Arc::ptr_eq(&first, &rebuilt));
    let retained = managers.manager_for(&original, &slot).await.unwrap();
    assert!(Arc::ptr_eq(&first, &retained));
    let old = Arc::downgrade(&first);
    drop(first);
    drop(retained);
    drop(slot);
    assert!(old.upgrade().is_none());
}

#[tokio::test]
async fn concurrent_calls_keep_their_own_state() {
    let state = configured(NO_PROMPTS);
    let runtime = &PromptRuntime::for_server(&state);
    let prompt = greeting("Hi");
    let (mut ada_state, mut grace_state) = (logging_state(), logging_state());
    let both = join(
        render(runtime, &mut ada_state, &prompt, "Ada"),
        render(runtime, &mut grace_state, &prompt, "Grace"),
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
    let runtime = &PromptRuntime::for_server(&state);
    let prompt = spec("greeting", "langfuse", "Hi", 1_i64);
    let built = runtime
        .managers
        .manager_for(&prompt, &Registration::default())
        .await;
    let Err(PromptRuntimeError::UnknownIntegration(name)) = built else {
        panic!("langfuse registers no prompt initializer");
    };
    assert_eq!(name, "langfuse");
    let mut logging = logging_state();
    let error = render(runtime, &mut logging, &prompt, "Ada")
        .await
        .unwrap_err();
    let cause = error.source.as_deref().unwrap();
    assert!(matches!(cause, PromptRuntimeError::UnknownIntegration(_)));
    assert_eq!(prompt_status(cause), 500);
    let message = error.message;
    assert_eq!(
        message,
        "no prompt initializer is registered for the integration"
    );
}

// the proxy consumes a registered prompt, so the SDK hook later sees no prompt key to run on
#[tokio::test]
async fn the_pre_call_consumes_a_registry_prompt_once() {
    let state = configured(NO_PROMPTS);
    let runtime = &PromptRuntime::for_server(&state);
    register(&state, &greeting("Hi")).await;
    let mut data: JsonMap = serde_json::from_str(
        r#"{
            "model": "gpt-4o",
            "messages": [{"role": "user", "content": "and you?"}],
            "prompt_id": "greeting",
            "prompt_environment": "development",
            "prompt_version": 1,
            "prompt_label": "welcome",
            "prompt_variables": {"name": "Ada"}
        }"#,
    )
    .unwrap();
    let mut logging = logging_state();
    let call_type = HookCallType::Known(CallType::Acompletion);
    process_prompt_template(&mut data, &mut logging, call_type, runtime.as_ref())
        .await
        .unwrap();
    assert_eq!(data["model"], "gpt-4");
    assert!(!data.contains_key("prompt_id"));
    assert!(!data.contains_key("prompt_environment"));
    assert!(!data.contains_key("prompt_version"));
    assert!(!data.contains_key("prompt_label"));
    assert!(!data.contains_key("prompt_variables"));
    let rendered = serde_json::to_string(&data["messages"]).unwrap();
    assert!(
        rendered.contains("Hi Ada") && rendered.contains("and you?"),
        "{rendered}"
    );
    let once = data.clone();
    prepare_chat(runtime, &mut logging, &mut data)
        .await
        .unwrap();
    assert_eq!(data, once);
    let remaining: JsonObject =
        serde_json::from_str(&serde_json::to_string(&data).unwrap()).unwrap();
    assert!(!should_run_prompt_hooks(&remaining, None, None, None));
}

// a prompt only a configured callback knows keeps its id for the SDK hook
#[tokio::test]
async fn an_unregistered_prompt_keeps_its_keys() {
    let state = configured(NO_PROMPTS);
    let runtime = &PromptRuntime::for_server(&state);
    let mut data: JsonMap =
        serde_json::from_str(r#"{"model": "gpt-4o", "messages": [], "prompt_id": "elsewhere"}"#)
            .unwrap();
    let mut logging = logging_state();
    let call_type = HookCallType::Known(CallType::Acompletion);
    process_prompt_template(&mut data, &mut logging, call_type, runtime.as_ref())
        .await
        .unwrap();
    assert_eq!(data["prompt_id"], "elsewhere");
    assert_eq!(data["model"], "gpt-4o");
}

#[tokio::test]
async fn callback_failure_frees_the_only_parallel_slot() {
    let directory = tempfile::tempdir().unwrap();
    fs::write(
        directory.path().join("greeting.prompt"),
        "---\ninput:\n  schema:\n    age: integer\n---\nSystem: Age {{age}}",
    )
    .unwrap();
    let source = format!(
        "{CONFIG}litellm_settings:\n  callbacks: [dotprompt]\n  global_prompt_directory: '{}'\n",
        directory.path().display()
    );
    let user = key(r#"{"max_parallel_requests":1}"#);
    let proxy = boot(&source, &[], user, answering(ANSWER)).await;
    let invalid = r#"{"model":"limited-chat","messages":[{"role":"user","content":"Hi"}],"prompt_id":"greeting","prompt_variables":{"age":"sensitive-value"}}"#;
    let failed = chat(&proxy, invalid).await;
    assert_eq!(failed.status.as_u16(), 400);
    assert!(!failed.text.contains("sensitive-value"));
    assert_eq!(provider_calls(&proxy), 0);
    let next = chat(&proxy, HELLO).await;
    assert_eq!(next.status.as_u16(), 200, "{}", next.text);
    assert_eq!(provider_calls(&proxy), 1);
    stop(&proxy).await;
}

#[test]
fn the_generic_fetch_keeps_its_headers_secret() {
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
}

#[tokio::test]
async fn no_controls_leave_the_request_alone() {
    let state = configured(NO_PROMPTS);
    let runtime = &PromptRuntime::for_server(&state);
    let mut logging = logging_state();
    let mut data: JsonMap =
        serde_json::from_str(r#"{"model":"ordinary","messages":[],"tools":[]}"#).unwrap();
    let before = data.clone();
    prepare_chat(runtime, &mut logging, &mut data)
        .await
        .unwrap();
    assert_eq!(data, before);
}

#[tokio::test]
async fn agent_compilation_returns_the_logging_handle() {
    use betterlite_router::prompt_dispatch::ports::CompilePromptCall;
    use betterlite_router_ports::completion_ports::prompts::PromptCompiler;
    let state = configured(NO_PROMPTS);
    let runtime = &PromptRuntime::for_server(&state);
    let logging = OwnCallLogging::handle(logging_state());
    let messages: Vec<Json> =
        serde_json::from_str(r#"[{"role":"user","content":"hello"}]"#).unwrap();
    let fields = JsonObject::new();
    let compiled = PromptCompiler::compile(
        runtime.as_ref(),
        CompilePromptCall {
            model: "litellm_agent/target",
            messages: &messages,
            non_default_params: &fields,
            prompt_id: None,
            prompt_variables: None,
            prompt_label: None,
            request: &fields,
            injected_for_every_deployment: true,
        },
        Some(&logging),
    )
    .await
    .unwrap();
    assert_eq!(compiled.model, "target");
    assert_eq!(compiled.messages, messages);
    let log = logging.state.lock().unwrap();
    assert_eq!(log.messages, Some(messages));
    assert_eq!(
        log.model_call_details["prompt_integration"],
        Json::Text("litellm_agent".to_owned())
    );
}

#[tokio::test]
async fn router_failure_keeps_the_cause_and_redacts_the_prompt() {
    use betterlite_router::prompt_dispatch::ports::CompilePromptCall;
    use betterlite_router_ports::completion_ports::prompts::PromptCompiler;
    use betterlite_sdk::router_completion::types::RouterError;
    use std::error::Error as _;
    let directory = tempfile::tempdir().unwrap();
    fs::write(
        directory.path().join("private-prompt.prompt"),
        "---\ninput:\n  schema:\n    age: integer\n---\nUser: {{age}}",
    )
    .unwrap();
    let state = configured(&format!(
        "litellm_settings:\n  global_prompt_directory: '{}'\n",
        directory.path().display()
    ));
    add_callback(&state, "dotprompt");
    let runtime = &PromptRuntime::for_server(&state);
    let params = JsonObject::new();
    let id = Json::Text("private-prompt".to_owned());
    let variables = Json::Object(JsonObject::from([(
        "age".to_owned(),
        Json::Text("private-value".to_owned()),
    )]));
    let request = CompilePromptCall {
        model: "openai/gpt-4",
        messages: &[],
        non_default_params: &params,
        prompt_id: Some(&id),
        prompt_variables: Some(&variables),
        prompt_label: None,
        request: &params,
        injected_for_every_deployment: true,
    };
    let Err(failure) = PromptCompiler::compile(runtime.as_ref(), request, None).await else {
        panic!("the prompt requires an integer");
    };
    assert!(failure.source().is_some());
    let cause = failure.source.as_ref();
    assert!(matches!(cause, PromptRuntimeError::Compile(_)));
    assert_eq!(prompt_status(cause), 400);
    assert!(!failure.to_string().contains("private-prompt"));
    let mapped = RouterError::from(failure);
    assert_eq!(mapped.class.metadata().status_code, 400);
    assert!(!mapped.to_string().contains("private-prompt"));
}

async fn response_merge(
    state: &ServerState,
    log: &mut LoggingState,
    request: &MergeRequest<'_>,
) -> Result<MergeAnswer, PromptManagerError> {
    let env = PrePostEnv {
        debug: DebugSettings::default(),
        globals: GlobalFlags::default(),
        decision: Decision {
            content: false,
            key_info: false,
        },
        redactor: &state.redactor,
        log: &TracingSink,
        input_callbacks: &[],
        sentry: None,
        logger_fn: None,
        now: Utc::now().fixed_offset(),
    };
    let mut context = LogContext {
        state: log,
        env: &env,
    };
    let responses = Responses::for_call(state, &mut context);
    let gate = HookRequest {
        prompt_id: request.prompt_id,
        non_default_params: request.non_default_params,
    };
    assert!(AsyncPromptPort::runs_prompt_hooks(&responses, &gate));
    assert!(!PromptManager::runs_prompt_hooks(&responses, &gate));
    let prompt = responses.async_merge_prompt(request).await?;
    assert!(PromptManager::runs_prompt_hooks(&responses, &gate));
    assert_eq!(
        responses
            .get_chat_completion_prompt(request)
            .unwrap()
            .messages,
        prompt.messages
    );
    Ok(prompt)
}

#[tokio::test]
async fn responses_validation_preserves_the_typed_source() {
    use betterlite_core::api::responses_create::error::CreateError;
    use betterlite_core::api::responses_provider_selection::prompting::PromptError;
    let state = configured(NO_PROMPTS);
    let params = serde_json::from_str(r#"{"prompt_variables":"private-value"}"#).unwrap();
    let request = MergeRequest {
        model: "openai/gpt-4",
        messages: &[],
        non_default_params: &params,
        prompt_id: Some("example"),
        prompt_variables: params.get("prompt_variables"),
        prompt_label: None,
        prompt_version: None,
        request_kwargs: &params,
    };
    let mut log = logging_state();
    let error = response_merge(&state, &mut log, &request)
        .await
        .unwrap_err();
    assert!(matches!(
        error.source.as_deref(),
        Some(PromptRuntimeError::Variables)
    ));
    assert_eq!(error.message, "prompt_variables must be an object");
    let mapped = CreateError::Prompt(PromptError::Manager(error));
    assert_eq!(
        mapped
            .sdk_failure("openai", "gpt-4", &state.redactor)
            .status,
        400
    );
}

#[tokio::test]
async fn responses_keep_client_sources_and_logging() {
    let directory = tempfile::tempdir().unwrap();
    let state = configured(&format!(
        "litellm_settings:\n  global_prompt_directory: '{}'\n",
        directory.path().display()
    ));
    add_callback(&state, "dotprompt");
    fs::write(
        directory.path().join("greeting.prompt"),
        "---\nmodel: gpt-4\n---\nSystem: Greet {{name}}",
    )
    .unwrap();
    let mut log = logging_state();
    let input = serde_json::from_str(
        r#"[{"type":"item_reference","id":"msg_42"},{"role":"user","content":"Hi"}]"#,
    )
    .unwrap();
    let client = input_to_chat_messages(Some(&input)).unwrap();
    let fields =
        serde_json::from_str(r#"{"prompt_id":"greeting","prompt_variables":{"name":"Lin"}}"#)
            .unwrap();
    let request = MergeRequest {
        model: "gpt-4o",
        messages: &client,
        non_default_params: &fields,
        prompt_id: Some("greeting"),
        prompt_variables: fields.get("prompt_variables"),
        prompt_label: None,
        prompt_version: None,
        request_kwargs: &fields,
    };
    let prompt = response_merge(&state, &mut log, &request).await.unwrap();
    assert_eq!(prompt.model, "gpt-4");
    assert_eq!(prompt.messages[1].source, Some(0));
    let merged = merge_prompt_management_input(&input, &prompt.messages).unwrap();
    let expected: JsonValue = serde_json::from_str(
        r#"[{"role":"system","content":"Greet Lin"},{"type":"item_reference","id":"msg_42"},{"role":"user","content":"Hi"}]"#,
    )
    .unwrap();
    assert_eq!(merged.input, expected);
    assert_eq!(log.messages.unwrap().len(), 2);
}

#[rstest]
#[case::ordinary(true)]
#[case::blocking(false)]
#[tokio::test]
async fn sdk_port_borrows_the_active_log(#[case] asynchronous: bool) {
    use betterlite_server_ops::policy_catalog_routes::sdk::ports::Deadline;
    let state = configured(&CONFIG.replace("{{upstream}}", "http://127.0.0.1:1/v1"));
    let handle = OwnCallLogging::handle(logging_state());
    let client = Client::from_server(&state).unwrap();
    let deployment = state.executor.deployments.first().unwrap().clone();
    let deadline = Deadline(deployment.timeout);
    let mut bridge = client.bridge();
    bridge.2.logging = Some(handle.clone());
    let calls = Arc::clone(&client.calls);
    let target = client
        .target(deployment, &bridge, &deadline, calls)
        .unwrap();
    let runtime = target.ports.prompt;
    let request = PromptRequest {
        model: "litellm_agent/target".to_owned(),
        messages: serde_json::from_str(r#"[{"role":"user","content":"Hi"}]"#).unwrap(),
        non_default_params: JsonObject::new(),
        prompt_id: Some("builder".to_owned()),
        prompt_variables: None,
        prompt_label: None,
        prompt_version: None,
    };
    assert!(runtime.should_run(
        request.prompt_id.as_deref(),
        &request.non_default_params,
        Some(&[])
    ));
    let answer = if asynchronous {
        runtime.async_completion_prompt(request).await
    } else {
        runtime.get_chat_completion_prompt(request).await
    }
    .unwrap();
    assert_eq!(answer.model, "target");
    assert_eq!(answer.messages[0].role, "user");
    assert_eq!(
        handle.state.lock().unwrap().model_call_details["prompt_integration"],
        Json::Text("litellm_agent".to_owned())
    );
}

#[rstest]
#[case::ordinary(true)]
#[case::blocking(false)]
#[tokio::test]
async fn an_unscoped_sdk_call_keeps_its_inputs(#[case] asynchronous: bool) {
    let runtime = Runtime {
        start: Instant::now(),
    };
    let request = PromptRequest {
        model: "litellm_agent/target".to_owned(),
        messages: serde_json::from_str(r#"[{"role":"user","content":"Unchanged"}]"#).unwrap(),
        non_default_params: serde_json::from_str(r#"{"temperature":0.2}"#).unwrap(),
        prompt_id: Some("builder".to_owned()),
        prompt_variables: None,
        prompt_label: None,
        prompt_version: None,
    };
    assert!(!runtime.should_run(Some("builder"), &JsonObject::new(), None));
    let messages = request.messages.clone();
    let params = request.non_default_params.clone();
    let outcome = if asynchronous {
        runtime.async_completion_prompt(request).await
    } else {
        runtime.get_chat_completion_prompt(request).await
    }
    .unwrap();
    assert_eq!(outcome.model, "litellm_agent/target");
    assert_eq!(outcome.messages, messages);
    assert_eq!(outcome.non_default_params, params);
}

const GREETING_QUERY: &str = "prompt_id=greeting&team=docs";

async fn serve_prompt(listener: &TcpListener, state: &ServerState, greeting: &str, query: &str) {
    use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
    let (mut connection, _) = listener.accept().await.unwrap();
    let mut reader = BufReader::new((&mut connection).take(4096));
    let mut received = String::new();
    while !received.ends_with("\r\n\r\n") {
        assert_ne!(reader.read_line(&mut received).await.unwrap(), 0);
    }
    assert!(received.starts_with(&format!("GET /beta/litellm_prompt_management?{query} ")));
    assert!(
        received
            .lines()
            .any(|line| line.split_once(':').is_some_and(|(name, value)| {
                name.eq_ignore_ascii_case("authorization") && value.trim() == "Bearer repository"
            }))
    );
    let registry = state.shared.prompts.try_write().unwrap();
    if !registry
        .in_memory_prompts
        .contains_key("remote::development")
    {
        assert_eq!(registry.in_memory_prompts.len(), 1);
    }
    drop(registry);
    let body = r#"{"prompt_template":[{"role":"system","content":"Hello {name}"}],"prompt_template_model":"gpt-4","prompt_template_optional_params":{"temperature":0.2}}"#.replace("Hello",greeting);
    let reply = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    connection.write_all(reply.as_bytes()).await.unwrap();
}

#[tokio::test]
async fn remote_fetch_releases_registry_and_reuses_the_cached_template() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let state = configured(NO_PROMPTS);
    let runtime = &PromptRuntime::for_server(&state);
    let prompt = serde_json::from_str(&format!(r#"{{"prompt_id":"greeting","litellm_params":{{"prompt_id":"greeting","prompt_integration":"generic_prompt_management","api_base":"http://{address}","api_key":"repository","provider_specific_query_params":{{"team":"docs"}}}}}}"#)).unwrap();
    register(&state, &prompt).await;
    let serve = serve_prompt(&listener, &state, "Hello", GREETING_QUERY);
    let mut data: JsonMap = serde_json::from_str(r#"{"model":"gpt-4o","messages":[],"prompt_id":"greeting","prompt_variables":{"name":"Ada"}}"#).unwrap();
    let mut log = logging_state();
    let call_type = HookCallType::Known(CallType::Acompletion);
    let fetch = process_prompt_template(&mut data, &mut log, call_type, runtime.as_ref());
    let ((), result) = timeout(Duration::from_secs(5_u64), join(serve, fetch))
        .await
        .unwrap();
    result.unwrap();
    assert!(
        serde_json::to_string(&data["messages"])
            .unwrap()
            .contains("Hello Ada")
    );
    let second = render(runtime, &mut log, &prompt, "Lin");
    let cached = timeout(Duration::from_secs(5_u64), second)
        .await
        .unwrap()
        .unwrap();
    assert!(cached.contains("Hello Lin"));
    assert!(listener.accept().now_or_never().is_none());
}

#[tokio::test]
async fn registered_file_uses_the_configured_directory() {
    let directory = tempfile::tempdir().unwrap();
    let state = configured(&format!(
        "litellm_settings:\n  global_prompt_directory: '{}'\n",
        directory.path().display()
    ));
    let runtime = &PromptRuntime::for_server(&state);
    let prompt = serde_json::from_str(r#"{"prompt_id":"greeting","litellm_params":{"prompt_integration":"dotprompt","prompt_id":"greeting"}}"#).unwrap();
    register(&state, &prompt).await;
    fs::write(
        directory.path().join("greeting.prompt"),
        "---\nmodel: gpt-4\n---\nUser: Hello {{name}}",
    )
    .unwrap();
    let mut log = logging_state();
    let rendered = render(runtime, &mut log, &prompt, "Lin").await.unwrap();
    assert!(rendered.contains("Hello Lin"));
}

mod errors;
mod order;
mod registrations;
mod streams;

mod monitoring;
