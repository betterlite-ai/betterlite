#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Router;
use axum::http::StatusCode;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request as Captured;
use betterlite_http_fixture::server::{Serving, serve_each};
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use rstest::rstest;
use tokio::task::JoinSet;
use tower::ServiceExt as _;

use super::support::{authenticated_request, body_json, config_with};
use crate::app::inference::router_completion::tests::install_router;
use crate::cache_settings_update::manager::{CacheParams, CacheReinit as _};
use crate::routes::tests::{router, state_in};
use crate::state::ServerState;

const TRANSCRIPTION: &str = "/v1/audio/transcriptions";
const SPEECH: &str = "/v1/audio/speech";
const AUTH: Option<&str> = Some("Bearer sk-test");
const JSON: [(&str, &str); 1] = [("content-type", "application/json")];
const TEXT: &str = r#"{"text":"hello"}"#;
const XAI_READS: &[&str] = &["XAI_API_KEY", "XAI_API_KEY"];
// the attempt leaves every OPENAI name to the transport, which reads each once in its route's order
const TRANSCRIPTION_READS: &[&str] = &[
    "OPENAI_ORGANIZATION",
    "OPENAI_API_KEY",
    "OPENAI_ORGANIZATION",
    "OPENAI_API_KEY",
];
const SPEECH_READS: &[&str] = &[
    "OPENAI_API_KEY",
    "OPENAI_ORGANIZATION",
    "OPENAI_API_KEY",
    "OPENAI_ORGANIZATION",
];

// whisper and tts groups of one keyless row each over a startup environment, with the reader as the Vault manager in Shared.secrets' cell
fn served(
    model: &str,
    base: Option<&str>,
    startup: (&str, &str),
    hosted: &[&str],
    reader: &Arc<RecordingReader>,
) -> (Arc<ServerState>, Router) {
    let params = base.map_or_else(
        || format!("{{model: {model}}}"),
        |url| format!("{{model: {model}, api_base: '{url}/v1'}}"),
    );
    let source = format!(
        "general_settings: {{master_key: sk-test}}\nrouter_settings: {{num_retries: 0}}\nmodel_list:\n  - model_name: whisper\n    model_info: {{id: heard}}\n    litellm_params: {params}\n  - model_name: tts\n    model_info: {{id: spoken}}\n    litellm_params: {params}"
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

async fn status(routes: &Router, uri: &str) -> StatusCode {
    let request = authenticated_request(uri, AUTH);
    routes.clone().oneshot(request).await.unwrap().status()
}

// the fixture's finish connects and joins a thread, so it runs off the runtime worker; a server that got no request answers an error
async fn finished(mock: Serving<Vec<Captured>>) -> Result<Vec<Captured>, FixtureError> {
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || mock.finish());
    tasks.join_next().await.unwrap().unwrap()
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
    TRANSCRIPTION_READS
)]
#[case::openai_speech(
    "openai/tts-1",
    "OPENAI_API_KEY",
    SPEECH,
    "POST /v1/audio/speech ",
    SPEECH_READS
)]
#[tokio::test]
async fn live_attempt_manager_key_beats_the_startup_copy_and_rotates(
    #[case] model: &str,
    #[case] name: &str,
    #[case] uri: &str,
    #[case] line: &str,
    #[case] reads: &[&str],
) {
    let mock = serve_each(vec![reply("200 OK", &JSON, TEXT); 2]).unwrap();
    let base = format!("http://{}", mock.address);
    let reader = Arc::new(RecordingReader::default());
    *reader.answers.lock().unwrap() = BTreeMap::from([(name.to_owned(), "managed".to_owned())]);
    let hosted = [name, "OPENAI_ORGANIZATION"];
    let (_, routes) = served(model, Some(&base), (name, "startup"), &hosted, &reader);
    assert_eq!(status(&routes, uri).await, StatusCode::OK);
    *reader.answers.lock().unwrap() = BTreeMap::from([(name.to_owned(), "rotated".to_owned())]);
    assert_eq!(status(&routes, uri).await, StatusCode::OK);
    let sent = finished(mock).await.unwrap();
    assert_eq!(sent.len(), 2);
    assert!(sent[0].line.starts_with(line), "{}", sent[0].line);
    assert_eq!(bearer(&sent[0]), Some("Bearer managed"));
    assert_eq!(bearer(&sent[1]), Some("Bearer rotated"));
    assert_eq!(*reader.reads.lock().unwrap(), reads);
}

#[tokio::test]
async fn live_attempt_unhosted_key_follows_the_live_map() {
    let mock = serve_each(vec![reply("200 OK", &JSON, TEXT); 2]).unwrap();
    let base = format!("http://{}", mock.address);
    let reader = Arc::new(RecordingReader::default());
    let managed = ("XAI_API_KEY".to_owned(), "managed".to_owned());
    *reader.answers.lock().unwrap() = BTreeMap::from([managed]);
    let startup = ("XAI_API_KEY", "startup");
    let hosted = ["GROQ_API_KEY"];
    let (state, routes) = served("xai/grok-stt", Some(&base), startup, &hosted, &reader);
    assert_eq!(status(&routes, TRANSCRIPTION).await, StatusCode::OK);
    let written = "written".to_owned();
    let live = &state.shared.live_secrets.environment;
    live.lock().await.insert("XAI_API_KEY".to_owned(), written);
    assert_eq!(status(&routes, TRANSCRIPTION).await, StatusCode::OK);
    let sent = finished(mock).await.unwrap();
    assert_eq!(bearer(&sent[0]), Some("Bearer startup"));
    assert_eq!(bearer(&sent[1]), Some("Bearer written"));
    assert!(reader.reads.lock().unwrap().is_empty());
}

// get_secret hands the transport a boolean base it cannot use, so nothing leaves; get_secret_str would fall on to OPENAI_API_BASE
#[rstest]
#[case::transcription("openai/whisper-1", TRANSCRIPTION)]
#[case::speech("openai/tts-1", SPEECH)]
#[tokio::test]
async fn live_attempt_boolean_base_sends_nothing(#[case] model: &str, #[case] uri: &str) {
    let mock = serve_each(vec![reply("200 OK", &JSON, TEXT)]).unwrap();
    let fallback = format!("http://{}/v1", mock.address);
    let reader = Arc::new(RecordingReader::default());
    let flag = ("OPENAI_BASE_URL".to_owned(), "True".to_owned());
    *reader.answers.lock().unwrap() = BTreeMap::from([flag]);
    let startup = ("OPENAI_API_BASE", fallback.as_str());
    let (state, routes) = served(model, None, startup, &["OPENAI_BASE_URL"], &reader);
    let key = ("OPENAI_API_KEY".to_owned(), "sk-live".to_owned());
    state
        .shared
        .live_secrets
        .environment
        .lock()
        .await
        .extend([key]);
    let response = routes
        .oneshot(authenticated_request(uri, AUTH))
        .await
        .unwrap();
    assert_ne!(response.status(), StatusCode::OK);
    let body = body_json(response).await.to_string();
    assert!(body.contains("OPENAI_BASE_URL"), "{body}");
    assert!(matches!(finished(mock).await, Err(FixtureError::NoRequest)));
    assert_eq!(*reader.reads.lock().unwrap(), ["OPENAI_BASE_URL"]);
}

// a manager miss with nothing behind it is still a single OPENAI_API_KEY read for the request
#[rstest]
#[case::transcription("openai/whisper-1", TRANSCRIPTION)]
#[case::speech("openai/tts-1", SPEECH)]
#[tokio::test]
async fn live_attempt_key_miss_reads_the_key_once(#[case] model: &str, #[case] uri: &str) {
    let mock = serve_each(vec![reply("200 OK", &JSON, TEXT)]).unwrap();
    let base = format!("http://{}", mock.address);
    let reader = Arc::new(RecordingReader::default());
    let startup = ("OPENAI_PROJECT", "unused");
    let (_, routes) = served(model, Some(&base), startup, &["OPENAI_API_KEY"], &reader);
    status(&routes, uri).await;
    drop(finished(mock).await);
    assert_eq!(*reader.reads.lock().unwrap(), ["OPENAI_API_KEY"]);
}

// a row that names no base sends to the live OPENAI_BASE_URL, while get_api_base reports the public host and never the live URL
#[rstest]
#[case::transcription("openai/whisper-1", TRANSCRIPTION)]
#[case::speech("openai/tts-1", SPEECH)]
#[tokio::test]
async fn live_attempt_live_base_is_sent_but_not_reported(#[case] model: &str, #[case] uri: &str) {
    let mock = serve_each(vec![reply("200 OK", &JSON, TEXT)]).unwrap();
    let base = format!("http://user:base-secret@{}/v1", mock.address);
    let reader = Arc::new(RecordingReader::default());
    let startup = ("OPENAI_BASE_URL", "http://startup.invalid/v1");
    let (state, routes) = served(model, None, startup, &[], &reader);
    let live = [
        ("OPENAI_BASE_URL".to_owned(), base),
        ("OPENAI_API_KEY".to_owned(), "sk-live".to_owned()),
    ];
    state
        .shared
        .live_secrets
        .environment
        .lock()
        .await
        .extend(live);
    let response = routes
        .oneshot(authenticated_request(uri, AUTH))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let reported = response.headers()["x-litellm-model-api-base"]
        .to_str()
        .unwrap();
    assert_eq!(reported, "https://api.openai.com");
    let sent = finished(mock).await.unwrap();
    assert_eq!(sent.len(), 1);
    assert!(
        sent[0].line.starts_with("POST /v1/audio/"),
        "{}",
        sent[0].line
    );
}

// the caching handler runs update_response_metadata again on a hit, so the cached answer reports get_api_base's value too
#[tokio::test]
async fn live_attempt_cache_hit_reports_the_public_host() {
    let mock = serve_each(vec![reply("200 OK", &JSON, TEXT)]).unwrap();
    let reader = Arc::new(RecordingReader::default());
    let startup = ("OPENAI_API_KEY", "sk-startup");
    let (state, routes) = served("openai/whisper-1", None, startup, &[], &reader);
    let base = format!("http://{}/v1", mock.address);
    let live = &state.shared.live_secrets.environment;
    live.lock().await.insert("OPENAI_BASE_URL".to_owned(), base);
    let params: CacheParams = serde_json::from_str(r#"{"type":"local"}"#).unwrap();
    state.shared.cache_reinit.init_cache(&params).unwrap();
    let construction = RouterConstruction::default();
    let installed = state
        .shared
        .router
        .install_from_config(&state.config, true, construction);
    assert!(installed.unwrap());
    let missed = reported(&state, &routes).await;
    let hit = reported(&state, &routes).await;
    assert_eq!(missed, ("https://api.openai.com".to_owned(), false));
    assert_eq!(hit, ("https://api.openai.com".to_owned(), true));
    assert_eq!(finished(mock).await.unwrap().len(), 1);
}

// one transcription's reported base and whether it came from the cache, once its cache write has landed
async fn reported(state: &ServerState, routes: &Router) -> (String, bool) {
    let request = authenticated_request(TRANSCRIPTION, AUTH);
    let response = routes.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let headers = response.headers();
    let base = headers["x-litellm-model-api-base"]
        .to_str()
        .unwrap()
        .to_owned();
    let writes = &state.shared.cache_writes.tasks;
    writes.close();
    writes.wait().await;
    writes.reopen();
    (base, headers.contains_key("x-litellm-cache-key"))
}
