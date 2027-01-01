#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Router;
use axum::http::StatusCode;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request as Captured;
use betterlite_http_fixture::server::{Serving, serve_each};
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use rstest::rstest;
use tokio::task::JoinSet;
use tower::ServiceExt as _;

use super::support::{authenticated_request, config_with};
use crate::app::inference::router_completion::tests::install_router;
use crate::routes::tests::{router, state_in};
use crate::state::ServerState;

const TRANSCRIPTION: &str = "/v1/audio/transcriptions";
const SPEECH: &str = "/v1/audio/speech";
const AUTH: Option<&str> = Some("Bearer sk-test");
const JSON: [(&str, &str); 1] = [("content-type", "application/json")];
const XAI_READS: &[&str] = &["XAI_API_KEY", "XAI_API_KEY"];
// per request the attempt reads the key once and the transport reads only the organization, as LiteLLM's openai branch does
const OPENAI_READS: &[&str] = &[
    "OPENAI_API_KEY",
    "OPENAI_ORGANIZATION",
    "OPENAI_API_KEY",
    "OPENAI_ORGANIZATION",
];

// whisper and tts groups of one keyless row each over a startup environment, with the reader as the Vault manager in Shared.secrets' cell
fn served(
    model: &str,
    base: &str,
    startup: (&str, &str),
    hosted: &[&str],
    reader: &Arc<RecordingReader>,
) -> (Arc<ServerState>, Router) {
    let source = format!(
        "general_settings: {{master_key: sk-test}}\nrouter_settings: {{num_retries: 0}}\nmodel_list:\n  - model_name: whisper\n    model_info: {{id: heard}}\n    litellm_params: {{model: {model}, api_base: '{base}/v1'}}\n  - model_name: tts\n    model_info: {{id: spoken}}\n    litellm_params: {{model: {model}, api_base: '{base}/v1'}}"
    );
    let (variable, value) = startup;
    let environment = BTreeMap::from([(variable.to_owned(), value.to_owned())]);
    let state = state_in(&config_with(&source, &[startup]), environment.clone());
    assert!(install_router(&state, false));
    *state.shared.live_secrets.environment.try_lock().unwrap() = environment;
    let names = hosted.iter().map(|name| (*name).to_owned()).collect();
    let live = live_with_reader(Arc::clone(reader), Some(names), Arc::default());
    *state.shared.secrets.manager.write().unwrap() = live.lookup.manager.read().unwrap().clone();
    let routes = router(Arc::clone(&state), Router::new(), Router::new());
    (state, routes)
}

async fn send(routes: &Router, uri: &str) {
    let request = authenticated_request(uri, AUTH);
    let response = routes.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

// the fixture's finish connects and joins a thread, so it runs off the runtime worker
async fn finished(mock: Serving<Vec<Captured>>) -> Vec<Captured> {
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || mock.finish());
    tasks.join_next().await.unwrap().unwrap().unwrap()
}

fn bearer(sent: &Captured) -> Option<&str> {
    sent.head
        .lines()
        .filter_map(|line| line.split_once(": "))
        .find(|(name, _)| name.eq_ignore_ascii_case("authorization"))
        .map(|(_, value)| value)
}

#[rstest]
#[case::xai(
    "xai/grok-stt",
    "XAI_API_KEY",
    TRANSCRIPTION,
    "POST /v1/stt ",
    XAI_READS
)]
#[case::openai(
    "openai/whisper-1",
    "OPENAI_API_KEY",
    TRANSCRIPTION,
    "POST /v1/audio/transcriptions ",
    OPENAI_READS
)]
#[case::openai_speech(
    "openai/tts-1",
    "OPENAI_API_KEY",
    SPEECH,
    "POST /v1/audio/speech ",
    OPENAI_READS
)]
#[tokio::test]
async fn live_attempt_manager_key_beats_the_startup_copy_and_rotates(
    #[case] model: &str,
    #[case] name: &str,
    #[case] uri: &str,
    #[case] line: &str,
    #[case] reads: &[&str],
) {
    let answer = reply("200 OK", &JSON, r#"{"text":"hello"}"#);
    let mock = serve_each(vec![answer; 2]).unwrap();
    let base = format!("http://{}", mock.address);
    let reader = Arc::new(RecordingReader::default());
    *reader.answers.lock().unwrap() = BTreeMap::from([(name.to_owned(), "managed".to_owned())]);
    let hosted = [name, "OPENAI_ORGANIZATION"];
    let (_, routes) = served(model, &base, (name, "startup"), &hosted, &reader);
    send(&routes, uri).await;
    *reader.answers.lock().unwrap() = BTreeMap::from([(name.to_owned(), "rotated".to_owned())]);
    send(&routes, uri).await;
    let sent = finished(mock).await;
    assert_eq!(sent.len(), 2);
    assert!(sent[0].line.starts_with(line), "{}", sent[0].line);
    assert_eq!(bearer(&sent[0]), Some("Bearer managed"));
    assert_eq!(bearer(&sent[1]), Some("Bearer rotated"));
    assert_eq!(*reader.reads.lock().unwrap(), reads);
}

#[tokio::test]
async fn live_attempt_unhosted_key_follows_the_live_map() {
    let answer = reply("200 OK", &JSON, r#"{"text":"hello"}"#);
    let mock = serve_each(vec![answer; 2]).unwrap();
    let base = format!("http://{}", mock.address);
    let reader = Arc::new(RecordingReader::default());
    let managed = ("XAI_API_KEY".to_owned(), "managed".to_owned());
    *reader.answers.lock().unwrap() = BTreeMap::from([managed]);
    let startup = ("XAI_API_KEY", "startup");
    let (state, routes) = served("xai/grok-stt", &base, startup, &["GROQ_API_KEY"], &reader);
    send(&routes, TRANSCRIPTION).await;
    let written = "written".to_owned();
    let live = &state.shared.live_secrets.environment;
    live.lock().await.insert("XAI_API_KEY".to_owned(), written);
    send(&routes, TRANSCRIPTION).await;
    let sent = finished(mock).await;
    assert_eq!(bearer(&sent[0]), Some("Bearer startup"));
    assert_eq!(bearer(&sent[1]), Some("Bearer written"));
    assert!(reader.reads.lock().unwrap().is_empty());
}
