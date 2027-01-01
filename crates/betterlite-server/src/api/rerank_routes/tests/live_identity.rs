use std::sync::Arc;

use axum::extract::Extension;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use betterlite_server_base::auth_context::testing::master_caller;
use tower::ServiceExt as _;

use crate::api::rerank_routes::routes;
use crate::state::ServerState;

use super::hosted::loaded;
use super::live_secrets::{Live, authorization};
use super::request;

const DEEPINFRA: &str = "deepinfra/rerank-model";
const DEEPINFRA_API_BASE: &str = "DEEPINFRA_API_BASE";
const DEEPINFRA_API_KEY: &str = "DEEPINFRA_API_KEY";
const DEEPINFRA_REPLY: &str =
    r#"{"request_id":"rerank-fixture","scores":[0.75,0.25],"input_tokens":3}"#;
// DirectRerank's startup map takes the config's environment_variables, and the live map never sees them
const STALE_STARTUP_KEY: &str =
    "model_list: []\nenvironment_variables:\n  DEEPINFRA_API_KEY: startup-stale-key\n";

#[tokio::test]
async fn live_identity_sends_the_manager_key_over_the_startup_one() {
    let live = Live::new(
        STALE_STARTUP_KEY,
        &[(DEEPINFRA_API_KEY, "vault-deepinfra-key")],
        &[DEEPINFRA_API_KEY],
    );
    let serving = live.upstream(DEEPINFRA_API_BASE, DEEPINFRA_REPLY).await;
    let (status, bytes) = live.rerank(DEEPINFRA, "").await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&bytes));
    assert_eq!(
        authorization(serving).as_deref(),
        Some("Bearer vault-deepinfra-key")
    );
}

#[tokio::test]
async fn live_identity_sends_a_changed_answer_on_the_next_call() {
    let live = Live::new(
        STALE_STARTUP_KEY,
        &[(DEEPINFRA_API_KEY, "first-key")],
        &[DEEPINFRA_API_KEY],
    );
    let first = live.upstream(DEEPINFRA_API_BASE, DEEPINFRA_REPLY).await;
    assert_eq!(live.rerank(DEEPINFRA, "").await.0, 200);
    assert_eq!(authorization(first).as_deref(), Some("Bearer first-key"));
    live.recording
        .answers
        .lock()
        .unwrap()
        .insert(DEEPINFRA_API_KEY.to_owned(), String::from("rotated-key"));
    let second = live.upstream(DEEPINFRA_API_BASE, DEEPINFRA_REPLY).await;
    assert_eq!(live.rerank(DEEPINFRA, "").await.0, 200);
    assert_eq!(authorization(second).as_deref(), Some("Bearer rotated-key"));
}

// with hosted_keys unset get_secret asks the manager for every name, so the reader sees each pass in order
#[tokio::test]
async fn live_identity_reads_the_base_then_the_key_in_the_keyless_first_pass() {
    let recording = Arc::new(RecordingReader::default());
    let (config, executor, mut shared_state) = loaded("model_list: []\n");
    shared_state.live_secrets = live_with_reader(Arc::clone(&recording), None, Arc::default());
    let state = Arc::new(ServerState::new(
        &config,
        Arc::new(executor),
        Arc::new(shared_state),
    ));
    let body = format!(r#"{{"model":"{DEEPINFRA}","query":"q","documents":["a","b"]}}"#);
    routes(&state, None)
        .layer(Extension(master_caller()))
        .oneshot(request("/v1/rerank", &body, Some("request-id")))
        .await
        .expect("the route answers");
    let reads = recording.reads.lock().unwrap().clone();
    let deepinfra: Vec<&str> = reads
        .iter()
        .map(String::as_str)
        .filter(|name| name.starts_with("DEEPINFRA_"))
        .collect();
    let both_passes = [
        DEEPINFRA_API_BASE,
        DEEPINFRA_API_KEY,
        DEEPINFRA_API_BASE,
        DEEPINFRA_API_KEY,
    ];
    assert_eq!(deepinfra.get(..4), Some(&both_passes[..]), "{reads:?}");
}

#[tokio::test]
async fn live_identity_reads_the_key_name_when_the_call_names_a_key() {
    let live = Live::new(
        STALE_STARTUP_KEY,
        &[(DEEPINFRA_API_KEY, "vault-deepinfra-key")],
        &[DEEPINFRA_API_KEY],
    );
    let serving = live.upstream(DEEPINFRA_API_BASE, DEEPINFRA_REPLY).await;
    let (status, bytes) = live.rerank(DEEPINFRA, r#","api_key":"call-key""#).await;
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&bytes));
    assert_eq!(authorization(serving).as_deref(), Some("Bearer call-key"));
    assert_eq!(live.reads(), [DEEPINFRA_API_KEY]);
}
