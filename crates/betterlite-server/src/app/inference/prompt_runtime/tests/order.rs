use crate::proxy_logging::adapters::limiter::loggers::logger_identity;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::registry::phases::CallbackList;
use std::collections::BTreeMap;
use std::fs;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use axum::routing::post;
use axum::{Router, serve};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_core::stream_log_assembly::LoggedStreamAssembler;
use betterlite_logging::logging_streams::assembler::ChatStreamAssembler;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_prompts::registry::mutation::prompt_registry_mutation::methods::PromptRegistryMutation as _;
use betterlite_prompts::registry::prompt_registry::RegistryPromptCallbacks;
use betterlite_prompts::registry::prompt_registry_helpers::registry_key_for_prompt;
use betterlite_prompts::startup_init::init::init_prompts;
use betterlite_router::prompt_dispatch::ports::CompilePromptCall;
use betterlite_router_ports::completion_ports::prompts::PromptCompiler;
use betterlite_vertex::gemini_response::logging::transform;
use futures_util::future::join;
use rstest::rstest;
use secrecy::SecretString;
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tokio::time::timeout;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use super::{NO_PROMPTS, configured, register, serve_prompt, spec};
use crate::app;
use crate::app::inference::chat_stream::tests::logging_state;
use crate::app::inference::prompt_runtime::PromptRuntime;
use crate::app::inference::prompt_runtime::chat::prepare_chat;
use crate::app::inference::tests::booted_proxy::{ANSWER, CHAT, CONFIG, read};
use crate::app::tests::started_state;
use crate::routes::tests::executor_and_shared;
use crate::server::application;
use crate::state::{ServerState, logging_wiring};

pub(super) async fn auto_detect(state: &ServerState, id: &str) -> String {
    let runtime = &PromptRuntime::for_server(state);
    let mut data: JsonMap = serde_json::from_str(&format!(r#"{{"model":"gpt-4o","messages":[],"prompt_id":"{id}","prompt_variables":{{"name":"Lin"}}}}"#)).unwrap();
    let mut log = logging_state();
    prepare_chat(runtime, &mut log, &mut data).await.unwrap();
    serde_json::to_string(&data["messages"]).unwrap()
}

#[tokio::test]
async fn startup_names_precede_inline_registrations() {
    let directory = tempfile::tempdir().unwrap();
    fs::write(
        directory.path().join("greeting.prompt"),
        "User: Directory {{name}}",
    )
    .unwrap();
    let config = ConfigLoader {lookup: BTreeMap::<String,String>::new()}.load(&format!(
        "litellm_settings:\n  callbacks: [dotprompt]\n  global_prompt_directory: '{}'\nprompts:\n  - prompt_id: outer\n    litellm_params:\n      prompt_integration: dotprompt\n      prompt_id: greeting\n      dotprompt_content: 'User: Inline {{{{name}}}}'\n",
        directory.path().display()
    )).unwrap();
    let (_router, state) = with_config_prompts(&config, None).await;
    let runtime = &PromptRuntime::for_server(&state);
    assert_eq!(runtime.configured().await.unwrap().managers.len(), 2);
    assert!(
        auto_detect(&state, "greeting")
            .await
            .contains("Directory Lin")
    );
    logging_wiring::Slot::wiring(&state)
        .unwrap()
        .pipeline
        .stop()
        .await;
}

#[tokio::test]
async fn startup_prompts_take_the_last_slot_before_proxy_hooks() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = format!("http://{}/v1", listener.local_addr().unwrap());
    let (router, state) = at_capacity(&upstream).await;
    let limiter = state.shared.proxy_logging.limiter.get().unwrap();
    assert!(limiter.stashes.is_empty());
    chat_with_last_slot(listener, router, &state).await;
    assert!(limiter.stashes.is_empty());
    logging_wiring::Slot::wiring(&state)
        .unwrap()
        .pipeline
        .stop()
        .await;
}

pub(super) async fn at_capacity(upstream: &str) -> (Router, Arc<ServerState>) {
    let mut source = CONFIG.replace("{{upstream}}", upstream).replace(
        "general_settings:",
        "general_settings:\n  always_include_stream_usage: false",
    );
    source.push_str(
        "prompts:\n  - prompt_id: outer\n    litellm_params:\n      prompt_integration: dotprompt\n      prompt_id: greeting\n      dotprompt_content: 'User: Inline {{name}}'\n",
    );
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&source)
    .unwrap();
    let capacity = last_prompt_slot(&config).await;
    let (router, state) = with_config_prompts(&config, Some(capacity)).await;
    assert!(auto_detect(&state, "greeting").await.contains("Inline Lin"));
    let admitted = state
        .shared
        .callbacks
        .read()
        .unwrap()
        .list_identities(CallbackList::Callbacks)
        .to_vec();
    assert_eq!(admitted.len(), capacity);
    assert!(!admitted.contains(&logger_identity("success")));
    (router, state)
}

async fn last_prompt_slot(config: &Config) -> usize {
    let control = started_state(config).await;
    let before_limiter = control
        .shared
        .callbacks
        .read()
        .unwrap()
        .list_identities(CallbackList::Callbacks)
        .iter()
        .position(|identity| identity == &logger_identity("success"))
        .unwrap();
    logging_wiring::Slot::wiring(&control)
        .unwrap()
        .pipeline
        .stop()
        .await;
    before_limiter.checked_add(1).unwrap()
}

async fn chat_with_last_slot(listener: TcpListener, router: Router, state: &ServerState) {
    let stashes = Arc::clone(&state.shared.proxy_logging.limiter.get().unwrap().stashes);
    let provider = Router::new().route(
        CHAT,
        post(move |body: String| async move {
            assert!(!stashes.is_empty());
            assert!(body.contains("Inline Lin"), "{body}");
            ([(header::CONTENT_TYPE, "application/json")], ANSWER)
        }),
    );
    let mut upstream = JoinSet::new();
    upstream.spawn(async move {
        serve(listener, provider).await.unwrap();
    });
    let body = r#"{"model":"limited-chat","messages":[{"role":"user","content":"Hi"}],"prompt_id":"greeting","prompt_variables":{"name":"Lin"}}"#;
    let request = Request::post(CHAT)
        .header(header::AUTHORIZATION, "Bearer sk-priority-master")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .unwrap();
    let answer = read(router.oneshot(request).await.unwrap()).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert!(answer.text.contains("Hello."));
    upstream.shutdown().await;
}

async fn with_config_prompts(
    config: &Config,
    capacity: Option<usize>,
) -> (Router, Arc<ServerState>) {
    let (executor, mut shared) = executor_and_shared(config, BTreeMap::new(), None);
    shared.stream_assembler = Arc::new(LoggedStreamAssembler {
        chat: ChatStreamAssembler,
        gemini: transform,
    });
    if let Some(limit) = capacity {
        shared.callbacks = Arc::new(RwLock::new(CallbackRegistry::new(limit)));
    }
    let mut callbacks = RegistryPromptCallbacks {
        registry: Arc::clone(&shared.callbacks),
    };
    let mut prompts = shared.prompts.write().await;
    prompts.callbacks = Arc::downgrade(&shared.callbacks);
    init_prompts(
        &mut prompts,
        &config.sections.prompts.prompts,
        None,
        &mut callbacks,
    )
    .unwrap();
    drop(prompts);
    let (router, state) = application(config, executor, Arc::new(shared), &TaskTracker::new())
        .await
        .unwrap();
    app::start(&state).await.unwrap();
    (router, state)
}

#[rstest]
#[case("success_callback: [dotprompt]")]
#[case("failure_callback: [dotprompt]")]
#[case("success_callback: [dotprompt]\n  failure_callback: [dotprompt]")]
#[tokio::test]
async fn phase_callbacks_supply_one_directory_manager(#[case] callbacks: &str) {
    let directory = tempfile::tempdir().unwrap();
    fs::write(
        directory.path().join("phase.prompt"),
        "User: Phase {{name}}",
    )
    .unwrap();
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&format!(
        "litellm_settings:\n  {callbacks}\n  global_prompt_directory: '{}'\n",
        directory.path().display()
    ))
    .unwrap();
    let state = started_state(&config).await;
    app::start(&state).await.unwrap();
    let runtime = &PromptRuntime::for_server(&state);
    assert_eq!(runtime.configured().await.unwrap().managers.len(), 1);
    assert!(auto_detect(&state, "phase").await.contains("Phase Lin"));
    logging_wiring::Slot::wiring(&state)
        .unwrap()
        .pipeline
        .stop()
        .await;
}

#[tokio::test]
async fn a_later_file_is_read_only_when_its_turn_arrives() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("later.prompt");
    fs::write(&path, "User: Before {{name}}").unwrap();
    let state = configured(NO_PROMPTS);
    register(&state, &spec("first", "dotprompt", "Hello", 1)).await;
    let mut later = spec("second", "dotprompt", "ignored", 1);
    later.litellm_params.prompt_id = Some("later".to_owned());
    later.litellm_params.extra.insert(
        "prompt_file".to_owned(),
        Json::Text(path.display().to_string()),
    );
    register(&state, &later).await;
    assert!(auto_detect(&state, "greeting").await.contains("Hello Lin"));
    fs::write(&path, "User: After {{name}}").unwrap();
    assert!(auto_detect(&state, "later").await.contains("After Lin"));
}

#[tokio::test]
async fn router_falls_back_to_generic_with_a_shared_backend_id() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let state = configured(NO_PROMPTS);
    let inline = spec("outer", "dotprompt", "Inline", 1);
    register(&state, &inline).await;
    let prompt = serde_json::from_str(&format!(r#"{{"prompt_id":"remote","litellm_params":{{"prompt_id":"greeting","prompt_integration":"generic_prompt_management","api_base":"http://{address}","api_key":"repository","provider_specific_query_params":{{"team":"docs"}}}}}}"#)).unwrap();
    register(&state, &prompt).await;
    let runtime = &PromptRuntime::for_server(&state);
    let managers = runtime.configured().await.unwrap().managers;
    assert_eq!(managers.len(), 2);
    assert_eq!(managers[0].integration_name(), "dotprompt");
    assert_eq!(managers[1].integration_name(), "generic_prompt");
    fetch_unrelated(&state, &listener).await;
    register(&state, &inline).await;
    let replaced = runtime.configured().await.unwrap().managers;
    assert!(Arc::ptr_eq(&managers[1], &replaced[0]));
    let mut callbacks = RegistryPromptCallbacks {
        registry: Arc::clone(&state.shared.callbacks),
    };
    state
        .shared
        .prompts
        .write()
        .await
        .remove_prompt(&registry_key_for_prompt(&inline), &mut callbacks);
    let remaining = runtime.configured().await.unwrap().managers;
    assert_eq!(remaining.len(), 1);
    assert!(Arc::ptr_eq(&managers[1], &remaining[0]));
}

async fn fetch_unrelated(state: &ServerState, listener: &TcpListener) {
    let runtime = &PromptRuntime::for_server(state);
    let fields = JsonObject::new();
    let id = Json::Text("unrelated".to_owned());
    let variables = Json::Object(JsonObject::from([(
        "name".to_owned(),
        Json::Text("Lin".to_owned()),
    )]));
    let call = CompilePromptCall {
        model: "gitlab/writer",
        messages: &[],
        non_default_params: &fields,
        prompt_id: Some(&id),
        prompt_variables: Some(&variables),
        prompt_label: None,
        request: &fields,
        injected_for_every_deployment: false,
    };
    let backend = serve_prompt(listener, state, "Remote", "prompt_id=unrelated&team=docs");
    let compile = PromptCompiler::compile(runtime.as_ref(), call, None);
    let ((), result) = timeout(Duration::from_secs(5), join(backend, compile))
        .await
        .unwrap();
    assert!(
        serde_json::to_string(&result.unwrap().messages)
            .unwrap()
            .contains("Remote Lin")
    );
}

#[tokio::test]
async fn a_prefix_winner_leaves_the_callback_directory_cold() {
    use super::add_callback;
    let directory = tempfile::tempdir().unwrap();
    let state = configured(&format!(
        "litellm_settings:
  global_prompt_directory: '{}'
",
        directory.path().display()
    ));
    add_callback(&state, "dotprompt");
    let path = directory.path().join("greeting.prompt");
    fs::write(&path, "User: Before {{name}}").unwrap();
    let runtime = &PromptRuntime::for_server(&state);
    let mut log = logging_state();
    let mut data: JsonMap = serde_json::from_str(
        r#"{"model":"litellm_agent/target","messages":[],"prompt_id":"greeting"}"#,
    )
    .unwrap();
    prepare_chat(runtime, &mut log, &mut data).await.unwrap();
    assert_eq!(data["model"], "target");
    fs::write(&path, "User: After {{name}}").unwrap();
    assert!(auto_detect(&state, "greeting").await.contains("After Lin"));
}

#[rstest]
#[case::same_settings(false)]
#[case::different_compile_flags(true)]
#[tokio::test]
async fn duplicate_inline_callbacks_keep_the_first_registration(#[case] ignore_model: bool) {
    let state = configured(NO_PROMPTS);
    register(&state, &spec("first", "dotprompt", "Hello", 1)).await;
    let mut second = spec("second", "dotprompt", "Hidden", 1);
    second.litellm_params.ignore_model = ignore_model;
    second.litellm_params.extra.insert(
        "prompt_data".to_owned(),
        serde_json::from_str(
            r#"{"only-second":{"content":"User: Hidden {{name}}","metadata":{}}}"#,
        )
        .unwrap(),
    );
    register(&state, &second).await;
    let runtime = &PromptRuntime::for_server(&state);
    assert_eq!(runtime.configured().await.unwrap().managers.len(), 1);
    assert_eq!(auto_detect(&state, "only-second").await, "[]");
    let mut callbacks = RegistryPromptCallbacks {
        registry: Arc::clone(&state.shared.callbacks),
    };
    state
        .shared
        .prompts
        .write()
        .await
        .remove_prompt(&registry_key_for_prompt(&second), &mut callbacks);
    assert!(auto_detect(&state, "greeting").await.contains("Hello Lin"));
}

#[rstest]
#[case::prefix_only(false)]
#[case::also_in_callbacks(true)]
#[tokio::test]
async fn failed_prefix_is_initialized_once_per_dispatch(#[case] configured_name: bool) {
    use super::add_callback;
    use crate::health_readiness::tests::support::capture_logs;
    use tracing::Level;
    use tracing::instrument::WithSubscriber as _;
    let state = configured(NO_PROMPTS);
    if configured_name {
        add_callback(&state, "gitlab");
    }
    register(&state, &spec("outer", "dotprompt", "Fallback", 1)).await;
    let runtime = &PromptRuntime::for_server(&state);
    let mut log = logging_state();
    let mut data: JsonMap = serde_json::from_str(r#"{"model":"gitlab/writer","messages":[],"prompt_id":"greeting","prompt_variables":{"name":"Lin"}}"#).unwrap();
    let (logs, guard) = capture_logs(Level::ERROR);
    let request = prepare_chat(runtime, &mut log, &mut data).with_current_subscriber();
    drop(guard);
    request.await.unwrap();
    assert_eq!(
        logs.contents()
            .matches("Gitlab configuration not found")
            .count(),
        1
    );
    assert_eq!(
        log.model_call_details["prompt_integration"],
        Json::Text("dotprompt".to_owned())
    );
    assert!(
        serde_json::to_string(&data["messages"])
            .unwrap()
            .contains("Fallback Lin")
    );
}

#[tokio::test]
async fn different_prompt_files_keep_separate_callbacks() {
    let state = configured(NO_PROMPTS);
    let mut first = spec("first", "dotprompt", "First", 1);
    first.litellm_params.extra.insert(
        "prompt_file".to_owned(),
        Json::Text("first.prompt".to_owned()),
    );
    let mut second = spec("second", "dotprompt", "Second", 1);
    second.litellm_params.extra.insert(
        "prompt_file".to_owned(),
        Json::Text("second.prompt".to_owned()),
    );
    register(&state, &first).await;
    register(&state, &second).await;
    let available = PromptRuntime::for_server(&state)
        .configured()
        .await
        .unwrap();
    assert_eq!(available.managers.len(), 2);
}

#[tokio::test]
async fn generic_admission_hides_matching_credentials() {
    let state = configured(NO_PROMPTS);
    let mut remote = spec("first", "generic_prompt_management", "Unused", 1);
    remote.litellm_params.api_key = Some(SecretString::from("private"));
    remote.litellm_params.api_base = Some("https://prompts.example/".to_owned());
    register(&state, &remote).await;
    remote.prompt_id = "second".to_owned();
    remote.litellm_params.api_base = Some("https://prompts.example".to_owned());
    remote
        .litellm_params
        .extra
        .insert("timeout".to_owned(), serde_json::from_str("30").unwrap());
    register(&state, &remote).await;
    let runtime = &PromptRuntime::for_server(&state);
    assert_eq!(runtime.configured().await.unwrap().managers.len(), 1);
    remote.litellm_params.ignore_optional_params = true;
    register(&state, &remote).await;
    assert_eq!(runtime.configured().await.unwrap().managers.len(), 2);
    remote.litellm_params.ignore_optional_params = false;
    remote.litellm_params.api_base = Some("https://other.example".to_owned());
    register(&state, &remote).await;
    assert_eq!(runtime.configured().await.unwrap().managers.len(), 2);
    remote.litellm_params.api_base =
        Some("https://user:private@prompts.example/?key=private".to_owned());
    register(&state, &remote).await;
    let callbacks = state.shared.callbacks.read().unwrap();
    let identities = callbacks.list_identities(CallbackList::Callbacks);
    assert_eq!(identities.len(), 1);
    assert!(!format!("{identities:?}").contains("private"));
}
