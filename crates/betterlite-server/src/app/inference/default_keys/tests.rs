#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve, serve_each};
use betterlite_models::provider_defaults_a::environment::EnvironmentLookup as _;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::deployment::openai_chain::OPENAI_ORGANIZATION;
use betterlite_provider::provider::Provider;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::class_name;
use betterlite_sdk::router_completion::types::AsyncAnswer;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use betterlite_secret_managers::secret_types::SecretAccessMode;
use rstest::rstest;
use secrecy::ExposeSecret as _;
use tokio::runtime::Handle;
use tokio::sync::Mutex as AsyncMutex;
use tokio::task::JoinSet;

use super::managed_environment::{ManagedEnvironment, Withheld, read_default};
use super::{AttemptCall, attempt_deployment};
use crate::app::inference::completion_target::Client;
use crate::app::inference::completion_target::targets::DeploymentPick as _;
use crate::app::inference::router_completion::chat_target::{ChatTarget, Leg};
use crate::app::inference::router_completion::router_completion;
use crate::app::inference::router_completion::tests::{chat_request, install_router, state_from};
use crate::proxy_router::handle::chat_params;
use crate::server::chat_setup::entry::RowInputs;
use crate::state::ServerState;

const RESPONSE: &str = r#"{"id":"answer","model":"gpt-4o","object":"chat.completion","created":1,"choices":[{"index":0,"message":{"role":"assistant","content":"hello"},"finish_reason":"stop"}]}"#;
const KEYS: &[&str] = &["OPENAI_API_KEY", "GROQ_API_KEY"];

fn upstream() -> Serving {
    let body = reply("200 OK", &[("content-type", "application/json")], RESPONSE);
    serve(body, Duration::ZERO).unwrap()
}

fn strings(values: &[(&str, &str)]) -> BTreeMap<String, String> {
    values
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

fn server(params: &str, variables: &[(&str, &str)]) -> Arc<ServerState> {
    let environment = strings(variables);
    let source = format!(
        "model_list:\n  - model_name: chat\n    model_info: {{id: startup}}\n    litellm_params: {{{params}}}\nrouter_settings:\n  num_retries: 0\n"
    );
    let state = state_from(&source, &environment);
    assert!(install_router(&state, false));
    *state.shared.live_secrets.environment.try_lock().unwrap() = environment;
    state
}

fn install(
    state: &ServerState,
    hosted: Option<&[&str]>,
    answers: &[(&str, &str)],
) -> Arc<RecordingReader> {
    let reader = Arc::new(RecordingReader::default());
    *reader.answers.lock().unwrap() = strings(answers);
    let keys = hosted.map(|names| names.iter().map(|name| (*name).to_owned()).collect());
    let live = live_with_reader(Arc::clone(&reader), keys, Arc::default());
    *state.shared.secrets.manager.write().unwrap() = live.lookup.manager.read().unwrap().clone();
    reader
}

async fn send(state: &Arc<ServerState>) {
    let router = router_completion(state).unwrap().completion;
    let answer = router.acompletion(chat_request(), None, None).await;
    assert!(matches!(answer.unwrap(), AsyncAnswer::Response(_)));
}

fn assert_header(head: &str, expected: &str) {
    let (name, value) = expected.split_once(": ").unwrap();
    let found = head
        .lines()
        .filter_map(|line| line.split_once(": "))
        .find(|(header, _)| header.eq_ignore_ascii_case(name));
    assert_eq!(found.map(|(_, sent)| sent), Some(value), "{name}");
}

#[rstest]
#[case::groq(&[], KEYS, "groq/llama-3.1-8b-instant", "groq-key", &["GROQ_API_KEY"])]
#[case::manager_only(&[], KEYS, "openai/gpt-4o", "managed", &["OPENAI_API_KEY"])]
#[case::wins_over_environment(&[("OPENAI_API_KEY", "startup")], KEYS, "openai/gpt-4o", "managed", &["OPENAI_API_KEY"])]
#[case::outside_hosted_keys(&[("OPENAI_API_KEY", "local")], &["GROQ_API_KEY"], "openai/gpt-4o", "local", &[])]
#[case::explicit_row(&[], KEYS, "openai/gpt-4o, api_key: own", "own", &[])]
#[tokio::test]
async fn default_key_provider_credentials(
    #[case] variables: &[(&str, &str)],
    #[case] hosted: &[&str],
    #[case] model: &str,
    #[case] expected: &str,
    #[case] reads: &[&str],
) {
    let mock = upstream();
    let params = format!("model: {model}, api_base: 'http://{}/v1'", mock.address);
    let state = server(&params, variables);
    let answers = [("OPENAI_API_KEY", "managed"), ("GROQ_API_KEY", "groq-key")];
    let reader = install(&state, Some(hosted), &answers);
    send(&state).await;
    let sent = mock.finish().unwrap();
    assert_eq!(sent.line, "POST /v1/chat/completions HTTP/1.1");
    assert_header(&sent.head, &format!("Authorization: Bearer {expected}"));
    assert_eq!(reader.reads.lock().unwrap().as_slice(), reads);
}

#[rstest]
#[case::key("", "OPENAI_API_KEY", "Authorization: Bearer")]
#[case::organization(", api_key: own", "OPENAI_ORGANIZATION", "OpenAI-Organization:")]
#[tokio::test]
async fn default_key_rotation(#[case] key: &str, #[case] name: &str, #[case] header: &str) {
    let headers = [("content-type", "application/json")];
    let mock = serve_each(vec![reply("200 OK", &headers, RESPONSE); 2]).unwrap();
    let base = format!("http://{}/v1", mock.address);
    let params = format!("model: openai/gpt-4o, api_base: '{base}'{key}");
    let state = server(&params, &[]);
    let reader = install(&state, Some(&[name, "GROQ_API_KEY"]), &[(name, "one")]);
    send(&state).await;
    *reader.answers.lock().unwrap() = strings(&[(name, "two")]);
    send(&state).await;
    let sent = mock.finish().unwrap();
    assert_eq!(sent.len(), 2);
    assert_header(&sent[0].head, &format!("{header} one"));
    assert_header(&sent[1].head, &format!("{header} two"));
    assert_eq!(*reader.reads.lock().unwrap(), [name, name]);
}

#[tokio::test]
async fn default_key_new_manager_changes_the_destination() {
    let first = upstream();
    let next = upstream();
    let base = format!("http://user:old@{}/v1", first.address);
    let initial = [("OPENAI_BASE_URL", base.as_str())];
    let state = server("model: openai/gpt-4o, api_key: own", &initial);
    send(&state).await;
    let replacement = format!("http://{}/private", next.address);
    let answers = [
        ("OPENAI_BASE_URL", replacement.as_str()),
        ("OPENAI_ORGANIZATION", "new"),
    ];
    let reader = install(&state, None, &answers);
    send(&state).await;
    let original = first.finish().unwrap();
    assert_eq!(original.line, "POST /v1/chat/completions HTTP/1.1");
    let sent = next.finish().unwrap();
    assert_eq!(sent.line, "POST /private/chat/completions HTTP/1.1");
    assert_header(&sent.head, "OpenAI-Organization: new");
    assert_header(&sent.head, "Authorization: Bearer own");
    let reads = answers.map(|(name, _)| name);
    assert_eq!(*reader.reads.lock().unwrap(), reads);
}

#[rstest]
#[case::read_write(SecretAccessMode::ReadAndWrite, "managed", &["OPENAI_API_KEY"])]
#[case::write_only(SecretAccessMode::WriteOnly, "local", &[])]
#[tokio::test]
async fn default_key_direct_attempt_respects_access(
    #[case] mode: SecretAccessMode,
    #[case] expected: &str,
    #[case] reads: &[&str],
) {
    let mock = upstream();
    let state = server("model: openai/gpt-4o", &[("OPENAI_API_KEY", "local")]);
    let reader = install(&state, Some(KEYS), &[("OPENAI_API_KEY", "managed")]);
    {
        let mut current = state.shared.secrets.manager.write().unwrap();
        Arc::make_mut(current.as_mut().unwrap()).access_mode = mode;
    }
    let parts = router_completion(&state).unwrap().completion.parts;
    let fields = format!(r#""api_base":"http://{}/v1","#, mock.address);
    let request = attempt("openai/gpt-4o", &fields);
    parts.sync_target.call(request, None).await.unwrap();
    let sent = mock.finish().unwrap();
    assert_header(&sent.head, &format!("Authorization: Bearer {expected}"));
    assert_eq!(reader.reads.lock().unwrap().as_slice(), reads);
}

#[rstest]
#[case::startup("startup", "openai/gpt-4o", r#""api_key":"override","#, "override", &[])]
#[case::added("added", "openai/gpt-4o", "", "fresh", &["OPENAI_API_KEY"])]
#[case::xai_to_openai("startup", "xai/grok-4", r#""custom_llm_provider":"openai","#, "startup", &[])]
#[tokio::test]
async fn default_key_retry_resolves_a_new_row(
    #[case] id: &str,
    #[case] model: &str,
    #[case] fields: &str,
    #[case] expected: &str,
    #[case] reads: &[&str],
) {
    let mock = upstream();
    let base = format!("http://{}/v1", mock.address);
    let params =
        format!("model: {model}, api_key: startup, use_xai_oauth: true, api_base: '{base}'");
    let state = server(&params, &[]);
    let startup = &state.executor.deployments[0];
    assert_eq!(startup.use_xai_oauth, model == "xai/grok-4");
    let answers = [("OPENAI_API_KEY", "fresh"), ("OPENAI_ORGANIZATION", "b")];
    let reader = install(&state, None, &answers);
    let parts = router_completion(&state).unwrap().completion.parts;
    let extra = format!(
        r#""model_info":{{"id":"{id}"}},{fields}"organization":"team-a","api_base":"{base}","#
    );
    let request = attempt(model, &extra);
    parts.async_target.retry(request, None).await.unwrap();
    let sent = mock.finish().unwrap();
    assert_header(&sent.head, &format!("Authorization: Bearer {expected}"));
    assert_eq!(sent.line, "POST /v1/chat/completions HTTP/1.1");
    assert_header(&sent.head, "OpenAI-Organization: team-a");
    assert!(!sent.body.contains("use_xai_oauth"));
    assert_eq!(reader.reads.lock().unwrap().as_slice(), reads);
}

#[rstest]
#[case::primary("api_key: primary,", "primary", "", "team")]
#[case::row("", "secondary", ", organization: row", "row")]
#[case::secondary("", "secondary", "", "team")]
#[tokio::test]
async fn default_key_settings_precede_the_manager(
    #[case] primary: &str,
    #[case] expected: &str,
    #[case] row: &str,
    #[case] org: &str,
) {
    let mock = upstream();
    let source = format!(
        "model_list:\n  - model_name: chat\n    litellm_params: {{model: openai/gpt-4o{row}}}\nlitellm_settings: {{{primary} openai_key: secondary, api_base: 'http://{}/v1', organization: team}}",
        mock.address
    );
    let state = state_from(&source, &BTreeMap::new());
    assert!(install_router(&state, false));
    let reader = install(&state, None, &[("OPENAI_API_KEY", "manager")]);
    send(&state).await;
    let sent = mock.finish().unwrap();
    assert_header(&sent.head, &format!("Authorization: Bearer {expected}"));
    assert_header(&sent.head, &format!("OpenAI-Organization: {org}"));
    assert!(reader.reads.lock().unwrap().is_empty());
}

fn environment_only(values: &[(&str, &str)]) -> LiveSecrets {
    LiveSecrets {
        lookup: Arc::new(SecretLookup::environment_only()),
        environment: Arc::new(AsyncMutex::new(strings(values))),
    }
}

#[tokio::test]
async fn default_key_lookup_discards_empty_and_boolean_secrets() {
    let secrets = environment_only(&[("EMPTY", ""), ("FLAG", "false"), ("KEY", "text")]);
    assert!(read_default(&secrets, "EMPTY").await.is_none());
    assert!(read_default(&secrets, "FLAG").await.is_none());
    let key = read_default(&secrets, "KEY").await.unwrap();
    assert_eq!(key.expose_secret(), "text");
}

#[tokio::test]
async fn default_key_pass_answers_its_reads_and_records_only_the_first_miss() {
    let lookup = ManagedEnvironment {
        secrets: environment_only(&[("KEY", "text"), ("OPENAI_ORGANIZATION", "team")]),
        runtime: Handle::current(),
        withheld: Some(Withheld::Organization),
        asked: AtomicBool::new(false),
    };
    let mut jobs = JoinSet::new();
    jobs.spawn_blocking(move || {
        assert_eq!(lookup.lookup("KEY").as_deref(), Some("text"));
        assert!(lookup.lookup("UNSET").is_none());
        assert!(!lookup.asked.load(Ordering::Relaxed));
        assert!(lookup.secret("OPENAI_ORGANIZATION").is_none());
        lookup.asked.into_inner()
    });
    assert!(jobs.join_next().await.unwrap().unwrap());
}

#[tokio::test]
async fn default_key_live_map_reaches_the_next_attempt() {
    let headers = [("content-type", "application/json")];
    let mock = serve_each(vec![reply("200 OK", &headers, RESPONSE); 2]).unwrap();
    let params = format!(
        "model: openai/gpt-4o, api_base: 'http://{}/v1'",
        mock.address
    );
    let state = server(&params, &[("OPENAI_API_KEY", "first")]);
    send(&state).await;
    let live = &state.shared.live_secrets.environment;
    let second = "second".to_owned();
    live.lock()
        .await
        .insert("OPENAI_API_KEY".to_owned(), second);
    send(&state).await;
    let sent = mock.finish().unwrap();
    assert_eq!(sent.len(), 2);
    assert_header(&sent[0].head, "Authorization: Bearer first");
    assert_header(&sent[1].head, "Authorization: Bearer second");
}

const ROUTED: &str = r#""model_info":{"id":"startup"},"#;
const ADDED: &str = r#""model_info":{"id":"added"},"#;
const BASES: &[&str] = &["OPENAI_BASE_URL", "OPENAI_API_BASE"];

fn attempt(model: &str, fields: &str) -> RequestMap {
    serde_json::from_str(&format!(
        r#"{{"model":"{model}",{fields}"messages":[{{"role":"user","content":"hi"}}]}}"#
    ))
    .unwrap()
}

fn tool_request(model: &str, fields: &str) -> RequestMap {
    let tool = r#"{"type":"function","function":{"name":"search"}}"#;
    let options = format!(r#"{fields}"api_key":"own","tools":[{tool}],"#);
    attempt(model, &options)
}

#[rstest]
#[case::direct("")]
#[case::routed(ROUTED)]
#[tokio::test]
async fn default_key_registered_base_keeps_openai(#[case] info: &str) {
    let state = server("model: gpt-4o", &[]);
    let answers = [("OPENAI_BASE_URL", "https://api.x.ai/v1")];
    let reader = install(&state, Some(BASES), &answers);
    let parts = router_completion(&state).unwrap().completion.parts;
    let request = tool_request("gpt-4o", &format!(r#"{info}"mock_response":"ok","#));
    parts.async_target.call(request, None).await.unwrap();
    assert_eq!(*reader.reads.lock().unwrap(), ["OPENAI_BASE_URL"]);
}

#[rstest]
#[case::renamed("azure_ai/gpt-5.4", "", "", &["AZURE_AI_API_BASE"])]
#[case::override_provider("gpt-5.4", ", api_base: 'http://127.0.0.1:1'", r#""custom_llm_provider":"azure","#, &[])]
#[tokio::test]
async fn default_key_azure_bridge_uses_resolved_provider(
    #[case] model: &str,
    #[case] base: &str,
    #[case] provider: &str,
    #[case] reads: &[&str],
) {
    let state = server(&format!("model: {model}{base}"), &[]);
    let reader = install(&state, None, &[("AZURE_AI_API_BASE", "http://127.0.0.1:1")]);
    let parts = router_completion(&state).unwrap().completion.parts;
    let request = tool_request(model, &format!("{ROUTED}{provider}"));
    let error = parts.async_target.call(request, None).await.unwrap_err();
    assert!(error.to_string().contains("responses call"), "{error}");
    assert_eq!(reader.reads.lock().unwrap().as_slice(), reads);
}

#[rstest]
#[case::flag("nope-xyz", r#""azure":true,"#, &[])]
#[case::deployment("nope-xyz", r#""deployment_id":"production","#, &[])]
#[case::fixed("nope-xyz", ROUTED, &[])]
#[case::malformed_managed_endpoint("datarobot/m", ROUTED, &["DATAROBOT_ENDPOINT"])]
#[case::added_row("datarobot/m", ADDED, &["DATAROBOT_ENDPOINT"])]
#[tokio::test]
async fn default_key_async_lookup_precedes_provider_override(
    #[case] model: &str,
    #[case] fields: &str,
    #[case] reads: &[&str],
) {
    let name = "DATAROBOT_ENDPOINT";
    let state = server("model: openai/gpt-4o", &[(name, "https://local.test")]);
    let reader = install(&state, Some(&[name]), &[(name, "https://[?token=private")]);
    let parts = router_completion(&state).unwrap().completion.parts;
    let request = attempt(model, &format!(r#"{fields}"mock_response":"ok","#));
    let error = parts.async_target.call(request, None).await.unwrap_err();
    assert_eq!(class_name(&error.class), "BadRequestError");
    assert_eq!(error.class.metadata().status_code, 400);
    assert!(!error.to_string().contains("private"));
    assert_eq!(reader.reads.lock().unwrap().as_slice(), reads);
}

const AZURE_BASE: &[&str] = &["AZURE_AI_API_BASE"];
const DECLARED: &str = "azure/gpt-4o, custom_llm_provider: azure_ai";

#[rstest]
#[case::prefix("azure_ai/gpt-4o", None, "", "gpt-4o", AZURE_BASE)]
#[case::declared(DECLARED, None, "", "azure/gpt-4o", AZURE_BASE)]
#[case::added_bad_fallback("openai/gpt-4o", Some("azure_ai/gpt-4o"), ADDED, "gpt-4o", AZURE_BASE)]
#[case::direct("gpt-4o", Some("mistral-large-latest"), r#""api_base":"BASE","custom_llm_provider":"azure","#, "mistral-large-latest", &[])]
#[case::fixed("gpt-4o", Some("gpt-4o"), r#""model_info":{"id":"startup"},"custom_llm_provider":"azure","#, "gpt-4o", &[])]
#[case::direct_flag("gpt-4o", Some("mistral-large-latest"), r#""api_base":"BASE","azure":true,"custom_llm_provider":"azure_ai","#, "mistral-large-latest", &[])]
#[case::fixed_flag("azure/gpt-4o", Some("azure/gpt-4o"), r#""model_info":{"id":"startup"},"azure":true,"custom_llm_provider":"openai","#, "gpt-4o", &[])]
#[tokio::test]
async fn default_key_azure_dispatch(
    #[case] startup: &str,
    #[case] model: Option<&str>,
    #[case] fields: &str,
    #[case] name: &str,
    #[case] reads: &[&str],
) {
    let mock = upstream();
    let base = format!("http://{}", mock.address);
    let malformed = [("AZURE_AI_API_BASE", "https://[broken")];
    let params = match fields {
        "" | ADDED => format!("model: {startup}, api_key: own, api_version: '2024-06-01'"),
        _ => format!("model: {startup}, api_base: '{base}'"),
    };
    let state = server(&params, if fields == ADDED { &malformed } else { &[] });
    let reader = install(&state, None, &[("AZURE_AI_API_BASE", &base)]);
    if let Some(given) = model {
        let parts = router_completion(&state).unwrap().completion.parts;
        let extra = fields.replace("BASE", &base);
        let options = format!(r#"{extra}"api_key":"own","api_version":"2024-06-01","#);
        let request = attempt(given, &options);
        parts.async_target.call(request, None).await.unwrap();
    } else {
        send(&state).await;
    }
    let sent = mock.finish().unwrap();
    let path = format!("POST /openai/deployments/{name}/chat/completions");
    assert!(sent.line.starts_with(&path), "{}", sent.line);
    assert_header(&sent.head, "api-key: own");
    assert_eq!(reader.reads.lock().unwrap().as_slice(), reads);
}

#[rstest]
#[case::direct("", None, &["OPENAI_BASE_URL"])]
#[case::routed(ROUTED, None, &["OPENAI_BASE_URL"])]
#[case::empty(ROUTED, Some(""), BASES)]
#[case::boolean(ROUTED, Some("True"), BASES)]
#[tokio::test]
async fn default_key_bridge_sees_managed_base(
    #[case] info: &str,
    #[case] first: Option<&str>,
    #[case] reads: &[&str],
) {
    let mock = upstream();
    let base = format!("http://{}/private", mock.address);
    let state = server("model: openai/gpt-5.4", &[]);
    let answers = [
        ("OPENAI_BASE_URL", first.unwrap_or(&base)),
        ("OPENAI_API_BASE", base.as_str()),
    ];
    let reader = install(&state, Some(BASES), &answers);
    let parts = router_completion(&state).unwrap().completion.parts;
    let request = tool_request("openai/gpt-5.4", info);
    parts.async_target.call(request, None).await.unwrap();
    let sent = mock.finish().unwrap();
    assert_eq!(sent.line, "POST /private/chat/completions HTTP/1.1");
    assert_eq!(reader.reads.lock().unwrap().as_slice(), reads);
}

async fn pick(
    state: &ServerState,
    mut request: RequestMap,
    call: AttemptCall<'_>,
) -> (ChatDeployment, RequestMap) {
    let calls = state.chat_calls().unwrap();
    let picker = ChatTarget {
        client: Arc::new(Client::over_calls(state, calls)),
        rows: Arc::new(RowInputs::new(
            &state.config,
            state.shared.environment.clone(),
            Arc::clone(&state.executor.model_cost),
            Arc::clone(&state.azure_runtime.composition),
        )),
        leg: Leg::Async,
    };
    let info = serde_json::from_str(r#"{"id":"startup"}"#).unwrap();
    request.insert("model_info".to_owned(), info);
    let (ready, arguments) = attempt_deployment(&picker, request, call).await.unwrap();
    (ready.pick(&arguments).unwrap(), arguments)
}

#[rstest]
#[case::disabled(false)]
#[case::enabled(true)]
#[tokio::test]
async fn default_key_xai_override_uses_merged_oauth(#[case] given: bool) {
    let params = format!("model: openai/gpt-4o, use_xai_oauth: {}", !given);
    let state = server(&params, &[]);
    let fields = format!(r#""custom_llm_provider":"xai","use_xai_oauth":{given},"#);
    let request = attempt("openai/gpt-4o", &fields);
    let (picked, _) = pick(&state, request, AttemptCall::Completion).await;
    assert_eq!(Provider::slug(&picked), "xai");
    assert!(picked.api_key.is_none());
    assert_eq!(picked.use_xai_oauth, given);
}

#[rstest]
#[case::endpoint("user-model", ", api_base: 'https://api.groq.com/openai/v1'", "groq", &["GROQ_API_KEY"])]
#[case::openai("openai/m", "", "openai", &["OPENAI_BASE_URL", "OPENAI_API_KEY"])]
#[case::aiohttp("aiohttp_openai/m", "", "aiohttp_openai", &["OPENAI_BASE_URL", "OPENAI_API_KEY"])]
#[tokio::test]
async fn default_key_picked_provider_and_redaction(
    #[case] model: &str,
    #[case] params: &str,
    #[case] slug: &str,
    #[case] reads: &[&str],
) {
    let state = server(&format!("model: {model}{params}"), &[]);
    let base = "https://user:password@host/v1?token=query-token";
    let answers = [
        ("OPENAI_BASE_URL", base),
        ("OPENAI_API_KEY", "managed-key"),
        ("GROQ_API_KEY", "managed-key"),
    ];
    let reader = install(&state, Some(reads), &answers);
    let request = chat_params(&state.config, 0).unwrap();
    let (picked, _) = pick(&state, request, AttemptCall::Completion).await;
    assert_eq!(Provider::slug(&picked), slug);
    Provider::from_deployment(&picked, &state.azure_runtime.composition).unwrap();
    let key = picked.api_key.as_ref().unwrap();
    assert_eq!(key.expose_secret(), "managed-key");
    assert_eq!(reader.reads.lock().unwrap().as_slice(), reads);
    let debug = format!("{picked:?}");
    assert!(debug.contains("ChatDeployment"));
    assert!(!debug.contains("password"));
    assert!(!debug.contains("query-token"));
    assert!(!debug.contains("managed-key"));
}

#[tokio::test]
async fn default_key_audio_xai_row_reads_the_hosted_key_per_attempt() {
    let params = "model: xai/grok-stt, api_base: 'http://127.0.0.1:1/v1'";
    let state = server(params, &[("XAI_API_KEY", "startup")]);
    let reader = install(&state, Some(&["XAI_API_KEY"]), &[("XAI_API_KEY", "first")]);
    let request = attempt("xai/grok-stt", "");
    let (first, _) = pick(&state, request.clone(), AttemptCall::Audio).await;
    assert_eq!(first.api_key.unwrap().expose_secret(), "first");
    *reader.answers.lock().unwrap() = strings(&[("XAI_API_KEY", "second")]);
    let (second, _) = pick(&state, request, AttemptCall::Audio).await;
    assert_eq!(second.api_key.unwrap().expose_secret(), "second");
    assert_eq!(
        *reader.reads.lock().unwrap(),
        ["XAI_API_KEY", "XAI_API_KEY"]
    );
}

// get_llm_provider reads no OPENAI name or litellm.api_base, so the attempt leaves base, key and organization to the OpenAI transport
#[tokio::test]
async fn default_key_audio_openai_row_leaves_the_transport_reads() {
    let source = "model_list:\n  - model_name: chat\n    model_info: {id: startup}\n    litellm_params: {model: openai/whisper-1}\nlitellm_settings: {api_base: 'https://settings.example/v1'}\n";
    let state = state_from(source, &BTreeMap::new());
    assert!(install_router(&state, false));
    let answers = [
        ("OPENAI_BASE_URL", "https://managed.example/v1"),
        ("OPENAI_API_KEY", "managed"),
        ("OPENAI_ORGANIZATION", "org"),
    ];
    let reader = install(&state, Some(&answers.map(|(name, _)| name)), &answers);
    let request = attempt("openai/whisper-1", r#""organization":"team","#);
    let (picked, arguments) = pick(&state, request, AttemptCall::Audio).await;
    assert_eq!(picked.api_base, "https://api.openai.com/v1");
    assert!(picked.api_key.is_none());
    assert!(picked.organization.is_none());
    assert!(!arguments.contains_key("custom_llm_provider"));
    assert!(!arguments.contains_key("api_base"));
    assert!(reader.reads.lock().unwrap().is_empty());
}

#[rstest]
#[case::responses(AttemptCall::Responses, None, &["OPENAI_API_KEY"])]
#[case::chat_chain(AttemptCall::Completion, Some("managed-org"), &["OPENAI_API_KEY", OPENAI_ORGANIZATION])]
#[tokio::test]
async fn default_key_responses_withholds_the_organization(
    #[case] call: AttemptCall<'static>,
    #[case] organization: Option<&str>,
    #[case] reads: &[&str],
) {
    let state = server("model: openai/gpt-4o", &[]);
    let answers = [
        ("OPENAI_API_KEY", "managed-key"),
        (OPENAI_ORGANIZATION, "managed-org"),
    ];
    let reader = install(
        &state,
        Some(&["OPENAI_API_KEY", OPENAI_ORGANIZATION]),
        &answers,
    );
    let (picked, _) = pick(&state, attempt("openai/gpt-4o", ""), call).await;
    let key = picked.api_key.as_ref().unwrap();
    assert_eq!(key.expose_secret(), "managed-key");
    assert_eq!(picked.organization.as_deref(), organization);
    let mut recorded = reader.reads.lock().unwrap().clone();
    recorded.sort_unstable();
    recorded.dedup();
    assert_eq!(recorded, reads);
}
