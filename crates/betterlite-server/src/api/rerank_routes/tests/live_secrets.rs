use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::extract::Extension;
use axum::http::Response;
use betterlite_core::api::request_destination::RequestData;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use betterlite_server_base::auth_context::testing::master_caller;
use rstest::rstest;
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
pub(in crate::api::rerank_routes) struct Live {
    state: Arc<ServerState>,
    pub(in crate::api::rerank_routes) recording: Arc<RecordingReader>,
    pub(in crate::api::rerank_routes) map: LiveMap,
}

impl Live {
    pub(in crate::api::rerank_routes) fn new(
        source: &str,
        answers: &[(&str, &str)],
        hosted: &[&str],
    ) -> Self {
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

    pub(in crate::api::rerank_routes) async fn upstream(&self, name: &str, body: &str) -> Serving {
        let serving = provider("200 OK", body);
        self.map
            .lock()
            .await
            .insert(name.to_owned(), format!("http://{}", serving.address));
        serving
    }

    // extra goes into the body after the documents, as more fields or an empty text
    pub(in crate::api::rerank_routes) async fn exchange(
        &self,
        model: &str,
        extra: &str,
    ) -> Response<Body> {
        let body = format!(r#"{{"model":"{model}","query":"q","documents":["a","b"]{extra}}}"#);
        routes(&self.state, None)
            .layer(Extension(master_caller()))
            .oneshot(request("/v1/rerank", &body, Some("request-id")))
            .await
            .expect("the route answers")
    }

    pub(in crate::api::rerank_routes) async fn rerank(
        &self,
        model: &str,
        extra: &str,
    ) -> (u16, Vec<u8>) {
        let response = self.exchange(model, extra).await;
        let status = response.status().as_u16();
        let bytes = to_bytes(response.into_body(), 0x0010_0000)
            .await
            .expect("the body reads");
        (status, bytes.to_vec())
    }

    pub(in crate::api::rerank_routes) fn reads(&self) -> Vec<String> {
        self.recording.reads.lock().unwrap().clone()
    }
}

fn pairs(values: &[(&str, &str)]) -> BTreeMap<String, String> {
    values
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

// a mock provider that answers every request with this status and JSON body
pub(in crate::api::rerank_routes) fn provider(status: &str, body: &str) -> Serving {
    let answer = reply(status, &[("content-type", "application/json")], body);
    serve(answer, Duration::ZERO).expect("the fixture serves")
}

// the body the provider got, compared as JSON objects so the key order does not matter
pub(in crate::api::rerank_routes) fn assert_body(sent: &str, expected: &str) {
    let body: RequestData = serde_json::from_str(sent).expect("the provider body");
    let wanted: RequestData = serde_json::from_str(expected).expect("the expected body");
    assert_eq!(body, wanted);
}

pub(in crate::api::rerank_routes) fn authorization(serving: Serving) -> Option<String> {
    let sent = serving.finish().expect("the upstream request");
    sent.head.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("authorization")
            .then(|| value.trim().to_owned())
    })
}

#[rstest]
#[case::huggingface(
    "huggingface/BAAI/bge-reranker-base",
    r#"[{"index":0,"score":0.9}]"#,
    "return_text"
)]
#[case::azure_ai("azure_ai/cohere-rerank-v3-english", UPSTREAM, "return_documents")]
#[case::fireworks("fireworks_ai/qwen3-reranker-8b", VOYAGE_REPLY, "return_documents")]
#[tokio::test]
async fn hosted_requests_leave_document_return_unset_when_omitted(
    #[case] model: &str,
    #[case] reply_body: &str,
    #[case] field: &str,
) {
    let serving = provider("200 OK", reply_body);
    let extra = format!(
        r#","api_key":"call-key","api_base":"http://{}""#,
        serving.address
    );
    let live = Live::new("model_list: []\n", &[], &[]);
    let (status, bytes) = live.rerank(model, &extra).await;
    assert_eq!(status, 200, "{}", String::from_utf8(bytes).unwrap());
    let sent = serving.finish().unwrap();
    let data: RequestData = serde_json::from_str(&sent.body).unwrap();
    assert!(!data.contains_key(field), "{}", sent.body);
}

#[tokio::test]
async fn a_cohere_key_held_in_the_manager_reaches_the_upstream() {
    let live = Live::new(
        "model_list: []\n",
        &[("COHERE_API_KEY", "vault-key")],
        &["COHERE_API_KEY"],
    );
    let serving = live.upstream("COHERE_API_BASE", UPSTREAM).await;
    assert_eq!(live.rerank(COHERE, "").await.0, 200);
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
    assert_eq!(live.rerank(COHERE, "").await.0, 200);
    assert_eq!(authorization(first).as_deref(), Some("Bearer first-key"));
    live.recording
        .answers
        .lock()
        .unwrap()
        .insert(String::from("COHERE_API_KEY"), String::from("rotated-key"));
    let second = live.upstream("COHERE_API_BASE", UPSTREAM).await;
    assert_eq!(live.rerank(COHERE, "").await.0, 200);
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
    assert_eq!(live.rerank(COHERE, "").await.0, 200);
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
    assert_eq!(live.rerank(COHERE, "").await.0, 200);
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
    assert_eq!(live.rerank("voyage/rerank-2", "").await.0, 200);
    assert_eq!(
        authorization(serving).as_deref(),
        Some("Bearer vault-voyage")
    );
    assert_eq!(live.reads(), ["VOYAGE_API_KEY"]);
}

#[tokio::test]
async fn user_base_prevents_key_lookup() {
    let name = "HOSTED_VLLM_API_KEY";
    let live = Live::new("model_list: []", &[(name, "proxy-key")], &[name]);
    let target = provider("200 OK", UPSTREAM);
    let extra = format!(
        r#","user_config":{{"model_list":[{{"model_name":"rank","litellm_params":{{"model":"hosted_vllm/rank","api_base":"http://{}"}}}}]}}"#,
        target.address
    );
    let (status, bytes) = live.rerank("rank", &extra).await;
    assert_eq!(status, 400, "{bytes:?}");
    assert!(live.reads().is_empty());
    assert!(matches!(target.finish(), Err(FixtureError::NoRequest)));
}
