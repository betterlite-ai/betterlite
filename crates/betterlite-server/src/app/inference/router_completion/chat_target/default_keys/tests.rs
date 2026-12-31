#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve, serve_each};
use betterlite_models::provider_defaults_a::environment::EnvironmentLookup as _;
use betterlite_sdk::router_completion::RouterCompletion;
use betterlite_sdk::router_completion::types::AsyncAnswer;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use betterlite_secret_managers::secret_types::SecretAccessMode;
use rstest::rstest;

use super::ManagedEnvironment;
use crate::app::inference::router_completion::router_completion;
use crate::app::inference::router_completion::tests::{chat_request, install_router, state_from};
use crate::state::ServerState;

const RESPONSE: &str = r#"{"id":"answer","model":"gpt-4o","object":"chat.completion","created":1,"choices":[{"index":0,"message":{"role":"assistant","content":"hello"},"finish_reason":"stop"}]}"#;
const KEYS: &[&str] = &["OPENAI_API_KEY", "GROQ_API_KEY"];

fn upstream() -> Serving {
    serve(
        reply("200 OK", &[("content-type", "application/json")], RESPONSE),
        Duration::ZERO,
    )
    .unwrap()
}

fn server(params: &str, variables: &[(&str, &str)]) -> Arc<ServerState> {
    let environment = variables
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    let source = format!(
        "model_list:\n  - model_name: chat\n    model_info: {{id: startup}}\n    litellm_params: {{{params}}}\nrouter_settings:\n  num_retries: 0\n"
    );
    let state = state_from(&source, &environment);
    assert!(install_router(&state, false));
    state
}

fn install(
    state: &ServerState,
    hosted: Option<&[&str]>,
    answers: &[(&str, &str)],
) -> Arc<RecordingReader> {
    let reader = Arc::new(RecordingReader::default());
    *reader.answers.lock().unwrap() = answers
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    let keys = hosted.map(|names| names.iter().map(|name| (*name).to_owned()).collect());
    let live = live_with_reader(Arc::clone(&reader), keys, Arc::default());
    *state.shared.secrets.manager.write().unwrap() = live.lookup.manager.read().unwrap().clone();
    reader
}

async fn send(router: &RouterCompletion) {
    let answer = router
        .acompletion(chat_request(), None, None)
        .await
        .unwrap();
    assert!(matches!(answer, AsyncAnswer::Response(_)));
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
#[case::manager_only(&[], KEYS, "", "managed", &["OPENAI_API_KEY"])]
#[case::wins_over_environment(&[("OPENAI_API_KEY", "startup")], KEYS, "", "managed", &["OPENAI_API_KEY"])]
#[case::outside_hosted_keys(&[("OPENAI_API_KEY", "local")], &["GROQ_API_KEY"], "", "local", &[])]
#[case::explicit_row(&[], KEYS, ", api_key: own", "own", &[])]
#[tokio::test]
async fn default_key_openai(
    #[case] variables: &[(&str, &str)],
    #[case] hosted: &[&str],
    #[case] key: &str,
    #[case] expected: &str,
    #[case] reads: &[&str],
) {
    let mock = upstream();
    let params = format!(
        "model: openai/gpt-4o, api_base: 'http://{}/v1'{key}",
        mock.address
    );
    let state = server(&params, variables);
    let reader = install(&state, Some(hosted), &[("OPENAI_API_KEY", "managed")]);
    let router = router_completion(&state).unwrap().completion;
    send(&router).await;
    let sent = mock.finish().unwrap();
    assert_eq!(sent.line, "POST /v1/chat/completions HTTP/1.1");
    assert_header(&sent.head, &format!("Authorization: Bearer {expected}"));
    assert_eq!(reader.reads.lock().unwrap().as_slice(), reads);
}

#[tokio::test]
async fn default_key_groq_uses_its_own_name() {
    let mock = upstream();
    let params = format!(
        "model: groq/llama-3.1-8b-instant, api_base: 'http://{}/v1'",
        mock.address
    );
    let state = server(&params, &[]);
    let reader = install(&state, Some(KEYS), &[("GROQ_API_KEY", "groq-key")]);
    let router = router_completion(&state).unwrap().completion;
    send(&router).await;
    assert_header(
        &mock.finish().unwrap().head,
        "Authorization: Bearer groq-key",
    );
    assert_eq!(*reader.reads.lock().unwrap(), ["GROQ_API_KEY"]);
}

#[rstest]
#[case::key("", "OPENAI_API_KEY", "Authorization: Bearer")]
#[case::organization(", api_key: own", "OPENAI_ORGANIZATION", "OpenAI-Organization:")]
#[tokio::test]
async fn default_key_rotation(#[case] key: &str, #[case] name: &str, #[case] header: &str) {
    let headers = [("content-type", "application/json")];
    let mock = serve_each(vec![reply("200 OK", &headers, RESPONSE); 2]).unwrap();
    let params = format!(
        "model: openai/gpt-4o, api_base: 'http://{}/v1'{key}",
        mock.address
    );
    let state = server(&params, &[]);
    let reader = install(&state, Some(&[name, "GROQ_API_KEY"]), &[(name, "one")]);
    let router = router_completion(&state).unwrap().completion;
    send(&router).await;
    reader
        .answers
        .lock()
        .unwrap()
        .insert(name.to_owned(), "two".to_owned());
    send(&router).await;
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
    let base = format!("http://{}/v1", first.address);
    let state = server(
        "model: openai/gpt-4o, api_key: own",
        &[("OPENAI_BASE_URL", &base)],
    );
    let router = router_completion(&state).unwrap().completion;
    send(&router).await;
    let replacement = format!("http://{}/private", next.address);
    let reader = install(
        &state,
        None,
        &[
            ("OPENAI_BASE_URL", &replacement),
            ("OPENAI_ORGANIZATION", "new"),
        ],
    );
    send(&router).await;
    assert_eq!(
        first.finish().unwrap().line,
        "POST /v1/chat/completions HTTP/1.1"
    );
    let sent = next.finish().unwrap();
    assert_eq!(sent.line, "POST /private/chat/completions HTTP/1.1");
    assert_header(&sent.head, "OpenAI-Organization: new");
    assert_eq!(
        *reader.reads.lock().unwrap(),
        ["OPENAI_BASE_URL", "OPENAI_ORGANIZATION"]
    );
}

#[rstest]
#[case::empty("")]
#[case::boolean("True")]
#[tokio::test]
async fn default_key_unset_first_base_uses_the_second_name(#[case] value: &str) {
    let mock = upstream();
    let base = format!("http://{}/v1", mock.address);
    let state = server(
        "model: openai/gpt-4o, api_key: own",
        &[("OPENAI_API_BASE", &base)],
    );
    let reader = install(
        &state,
        Some(&["OPENAI_BASE_URL"]),
        &[("OPENAI_BASE_URL", value)],
    );
    let router = router_completion(&state).unwrap().completion;
    send(&router).await;
    assert_header(&mock.finish().unwrap().head, "Authorization: Bearer own");
    assert_eq!(*reader.reads.lock().unwrap(), ["OPENAI_BASE_URL"]);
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
    let router = router_completion(&state).unwrap().completion;
    let request = serde_json::from_str(&format!(
        r#"{{"model":"openai/gpt-4o","api_base":"http://{}/v1","messages":[{{"role":"user","content":"hi"}}]}}"#,
        mock.address
    )).unwrap();
    router.parts.sync_target.call(request, None).await.unwrap();
    assert_header(
        &mock.finish().unwrap().head,
        &format!("Authorization: Bearer {expected}"),
    );
    assert_eq!(reader.reads.lock().unwrap().as_slice(), reads);
}

#[tokio::test]
async fn default_key_retry_resolves_a_new_row() {
    let mock = upstream();
    let state = server("model: openai/gpt-4o, api_key: startup", &[]);
    let reader = install(&state, Some(KEYS), &[("OPENAI_API_KEY", "fresh")]);
    let router = router_completion(&state).unwrap().completion;
    let request = serde_json::from_str(&format!(
        r#"{{"model":"openai/gpt-4o","model_info":{{"id":"added"}},"api_base":"http://{}/v1","messages":[{{"role":"user","content":"hi"}}]}}"#,
        mock.address
    )).unwrap();
    router
        .parts
        .async_target
        .retry(request, None)
        .await
        .unwrap();
    assert_header(&mock.finish().unwrap().head, "Authorization: Bearer fresh");
    assert_eq!(*reader.reads.lock().unwrap(), ["OPENAI_API_KEY"]);
}

#[rstest]
#[case::primary("api_key: primary,", "primary")]
#[case::secondary("", "secondary")]
#[tokio::test]
async fn default_key_settings_precede_the_manager(#[case] primary: &str, #[case] expected: &str) {
    let mock = upstream();
    let source = format!(
        "model_list:\n  - model_name: chat\n    litellm_params: {{model: openai/gpt-4o}}\nlitellm_settings: {{{primary} openai_key: secondary, api_base: 'http://{}/v1', organization: team}}",
        mock.address
    );
    let state = state_from(&source, &BTreeMap::new());
    assert!(install_router(&state, false));
    let reader = install(&state, None, &[("OPENAI_API_KEY", "manager")]);
    let router = router_completion(&state).unwrap().completion;
    send(&router).await;
    let sent = mock.finish().unwrap();
    assert_header(&sent.head, &format!("Authorization: Bearer {expected}"));
    assert_header(&sent.head, "OpenAI-Organization: team");
    assert!(reader.reads.lock().unwrap().is_empty());
}

#[test]
fn default_key_lookup_discards_empty_and_boolean_secrets() {
    let environment = BTreeMap::from([
        ("EMPTY".to_owned(), String::new()),
        ("FLAG".to_owned(), "false".to_owned()),
        ("KEY".to_owned(), "text".to_owned()),
    ]);
    let lookup = ManagedEnvironment {
        secrets: Arc::new(SecretLookup::environment_only()),
        environment: &environment,
    };
    assert!(lookup.lookup("EMPTY").is_none());
    assert!(lookup.lookup("FLAG").is_none());
    assert_eq!(lookup.lookup("KEY").as_deref(), Some("text"));
}

#[tokio::test]
async fn default_key_managed_base_replaces_stale_basic_auth() {
    let mock = upstream();
    let startup = format!("http://user:old@{}/v1", mock.address);
    let managed = format!("http://{}/v1", mock.address);
    let state = server(
        "model: openai/gpt-4o, api_key: own",
        &[("OPENAI_BASE_URL", &startup)],
    );
    let reader = install(
        &state,
        Some(&["OPENAI_BASE_URL"]),
        &[("OPENAI_BASE_URL", &managed)],
    );
    let router = router_completion(&state).unwrap().completion;
    send(&router).await;
    assert_header(&mock.finish().unwrap().head, "Authorization: Bearer own");
    assert_eq!(*reader.reads.lock().unwrap(), ["OPENAI_BASE_URL"]);
}

#[tokio::test]
async fn default_key_merged_key_overrides_the_startup_default() {
    let mock = upstream();
    let params = format!(
        "model: openai/gpt-4o, api_base: 'http://{}/v1'",
        mock.address
    );
    let state = server(&params, &[("OPENAI_API_KEY", "startup")]);
    let reader = install(&state, Some(KEYS), &[("OPENAI_API_KEY", "manager")]);
    let router = router_completion(&state).unwrap().completion;
    let request = serde_json::from_str(
        r#"{"model":"openai/gpt-4o","model_info":{"id":"startup"},"api_key":"override","messages":[{"role":"user","content":"hi"}]}"#,
    ).unwrap();
    router.parts.async_target.call(request, None).await.unwrap();
    assert_header(
        &mock.finish().unwrap().head,
        "Authorization: Bearer override",
    );
    assert!(reader.reads.lock().unwrap().is_empty());
}
