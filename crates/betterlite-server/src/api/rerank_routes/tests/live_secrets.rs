use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::Extension;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use betterlite_server_base::auth_context::testing::master_caller;
use tokio::sync::Mutex as AsyncMutex;
use tower::ServiceExt as _;

use crate::api::rerank_routes::routes;
use crate::state::ServerState;

use super::hosted::{UPSTREAM, loaded};
use super::request;

const COHERE: &str = "cohere/rerank-english-v3.0";
const VOYAGE_REPLY: &str = r#"{"data":[{"index":1,"relevance_score":0.2},{"index":0,"relevance_score":0.9}],"usage":{"total_tokens":5}}"#;

type LiveMap = Arc<AsyncMutex<BTreeMap<String, String>>>;

// a server whose LiveSecrets asks the recording reader for the hosted names and the shared map for the rest
struct Live {
    state: Arc<ServerState>,
    recording: Arc<RecordingReader>,
    map: LiveMap,
}

impl Live {
    fn new(source: &str, answers: &[(&str, &str)], hosted: &[&str]) -> Self {
        let recording = Arc::new(RecordingReader::default());
        recording.answers.lock().unwrap().extend(pairs(answers));
        let map: LiveMap = Arc::default();
        let (config, executor, mut shared_state) = loaded(source);
        shared_state.live_secrets = live_with_reader(
            Arc::clone(&recording),
            Some(hosted.iter().map(|name| (*name).to_owned()).collect()),
            Arc::clone(&map),
        );
        let state = Arc::new(ServerState::new(
            &config,
            Arc::new(executor),
            Arc::new(shared_state),
        ));
        Self {
            state,
            recording,
            map,
        }
    }

    async fn upstream(&self, name: &str, body: &str) -> Serving {
        let answer = reply("200 OK", &[("content-type", "application/json")], body);
        let serving = serve(answer, Duration::ZERO).expect("the fixture serves");
        self.map
            .lock()
            .await
            .insert(name.to_owned(), format!("http://{}", serving.address));
        serving
    }

    async fn rerank(&self, model: &str) -> u16 {
        let body = format!(r#"{{"model":"{model}","query":"q","documents":["a","b"]}}"#);
        let response = routes(&self.state, None)
            .layer(Extension(master_caller()))
            .oneshot(request("/v1/rerank", &body, Some("request-id")))
            .await
            .expect("the route answers");
        response.status().as_u16()
    }

    fn reads(&self) -> Vec<String> {
        self.recording.reads.lock().unwrap().clone()
    }
}

fn pairs(values: &[(&str, &str)]) -> BTreeMap<String, String> {
    values
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

fn authorization(serving: Serving) -> Option<String> {
    let sent = serving.finish().expect("the upstream request");
    sent.head.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("authorization")
            .then(|| value.trim().to_owned())
    })
}

#[tokio::test]
async fn a_cohere_key_held_in_the_manager_reaches_the_upstream() {
    let live = Live::new(
        "model_list: []\n",
        &[("COHERE_API_KEY", "vault-key")],
        &["COHERE_API_KEY"],
    );
    let serving = live.upstream("COHERE_API_BASE", UPSTREAM).await;
    assert_eq!(live.rerank(COHERE).await, 200);
    assert_eq!(authorization(serving).as_deref(), Some("Bearer vault-key"));
    assert_eq!(live.reads(), ["COHERE_API_KEY"]);
}

#[tokio::test]
async fn a_changed_manager_answer_reaches_the_next_call() {
    let live = Live::new(
        "model_list: []\n",
        &[("COHERE_API_KEY", "first-key")],
        &["COHERE_API_KEY"],
    );
    let first = live.upstream("COHERE_API_BASE", UPSTREAM).await;
    assert_eq!(live.rerank(COHERE).await, 200);
    assert_eq!(authorization(first).as_deref(), Some("Bearer first-key"));
    live.recording
        .answers
        .lock()
        .unwrap()
        .insert(String::from("COHERE_API_KEY"), String::from("rotated-key"));
    let second = live.upstream("COHERE_API_BASE", UPSTREAM).await;
    assert_eq!(live.rerank(COHERE).await, 200);
    assert_eq!(authorization(second).as_deref(), Some("Bearer rotated-key"));
}

#[tokio::test]
async fn a_cohere_key_outside_hosted_keys_comes_from_the_map() {
    let live = Live::new(
        "model_list: []\n",
        &[("COHERE_API_KEY", "vault-key")],
        &["VOYAGE_API_KEY"],
    );
    live.map
        .lock()
        .await
        .insert(String::from("COHERE_API_KEY"), String::from("map-key"));
    let serving = live.upstream("COHERE_API_BASE", UPSTREAM).await;
    assert_eq!(live.rerank(COHERE).await, 200);
    assert_eq!(authorization(serving).as_deref(), Some("Bearer map-key"));
    assert!(live.reads().is_empty());
}

#[tokio::test]
async fn a_settings_api_key_is_sent_without_a_manager_read() {
    let live = Live::new(
        "model_list: []\nlitellm_settings:\n  api_key: settings-key\n",
        &[("COHERE_API_KEY", "vault-key")],
        &["COHERE_API_KEY"],
    );
    let serving = live.upstream("COHERE_API_BASE", UPSTREAM).await;
    assert_eq!(live.rerank(COHERE).await, 200);
    assert_eq!(
        authorization(serving).as_deref(),
        Some("Bearer settings-key")
    );
    assert!(live.reads().is_empty());
}

#[tokio::test]
async fn a_voyage_key_is_read_once_and_passed_to_the_leaf() {
    let live = Live::new(
        "model_list: []\n",
        &[("VOYAGE_API_KEY", "vault-voyage")],
        &["VOYAGE_API_KEY"],
    );
    let serving = live.upstream("VOYAGE_API_BASE", VOYAGE_REPLY).await;
    assert_eq!(live.rerank("voyage/rerank-2").await, 200);
    assert_eq!(
        authorization(serving).as_deref(),
        Some("Bearer vault-voyage")
    );
    assert_eq!(live.reads(), ["VOYAGE_API_KEY"]);
}
