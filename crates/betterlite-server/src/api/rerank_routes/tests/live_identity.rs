use std::sync::Arc;

use axum::extract::Extension;
use betterlite_core::api::rerank_provider_plan::plan::RerankIdentity as _;
use betterlite_models::resolution::ResolutionRequest;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use betterlite_server_base::auth_context::testing::master_caller;
use secrecy::{ExposeSecret as _, SecretString};
use tower::ServiceExt as _;

use crate::api::rerank_routes::direct::DirectRerank;
use crate::api::rerank_routes::live_identity::LiveIdentity;
use crate::api::rerank_routes::routes;
use crate::app::inference::evals::tests::capture;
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

// a server whose LiveSecrets asks the recording reader, for every name when hosted is None
pub(super) fn reader_state(
    recording: &Arc<RecordingReader>,
    hosted: Option<Vec<String>>,
) -> Arc<ServerState> {
    let (config, executor, mut shared_state) = loaded("model_list: []\n");
    shared_state.live_secrets = live_with_reader(Arc::clone(recording), hosted, Arc::default());
    Arc::new(ServerState::new(
        &config,
        Arc::new(executor),
        Arc::new(shared_state),
    ))
}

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
    let state = reader_state(&recording, None);
    let body = format!(r#"{{"model":"{DEEPINFRA}","query":"q","documents":["a","b"]}}"#);
    routes(&state, None)
        .layer(Extension(master_caller()))
        .oneshot(request("/v1/rerank", &body, Some("request-id")))
        .await
        .expect("the route answers");
    let reads = recording.reads.lock().unwrap();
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

// get_llm_provider's deepinfra endpoint branch overwrites the call's key with get_secret_str, on the second pass too
#[tokio::test]
async fn live_identity_reads_the_endpoint_key_over_the_call_key() {
    let recording = Arc::new(RecordingReader::default());
    recording.answers.lock().unwrap().insert(
        DEEPINFRA_API_KEY.to_owned(),
        String::from("vault-deepinfra-key"),
    );
    let state = reader_state(&recording, Some(vec![DEEPINFRA_API_KEY.to_owned()]));
    let tables = DirectRerank::from_server(&state).tables;
    let identity = LiveIdentity {
        snapshot: tables.model_cost.load(),
        tables,
    };
    let call_key = SecretString::from("call-key");
    let request = ResolutionRequest {
        model: "rerank-model",
        custom_llm_provider: None,
        api_base: Some("https://api.deepinfra.com/v1/openai"),
        api_key: Some(&call_key),
    };
    let resolved = identity.resolve(&request).await.unwrap();
    assert_eq!(resolved.provider.slug(), "deepinfra");
    let key = resolved.api_key.expect("the endpoint key");
    assert_eq!(key.expose_secret(), "vault-deepinfra-key");
    assert_eq!(
        recording.reads.lock().unwrap().first().map(String::as_str),
        Some(DEEPINFRA_API_KEY)
    );
    // an unset DEEPINFRA_API_KEY leaves dynamic_api_key None, so the dispatcher falls back to the call's key
    recording.answers.lock().unwrap().clear();
    let unanswered = identity.resolve(&request).await.unwrap();
    assert_eq!(unanswered.provider.slug(), "deepinfra");
    assert!(unanswered.api_key.is_none());
}

// set_hidden_params asks get_llm_provider for the base on every call, so a changed DEEPINFRA_API_BASE reaches the next header
#[tokio::test]
async fn live_identity_stamps_a_changed_environment_base_on_the_next_call() {
    let live = Live::new(
        STALE_STARTUP_KEY,
        &[(DEEPINFRA_API_KEY, "vault-deepinfra-key")],
        &[DEEPINFRA_API_KEY],
    );
    let app = routes(&live.state, None).layer(Extension(master_caller()));
    let body = format!(r#"{{"model":"{DEEPINFRA}","query":"q","documents":["a","b"]}}"#);
    let first = live.upstream(DEEPINFRA_API_BASE, DEEPINFRA_REPLY).await;
    let first_base = format!("http://{}", first.address);
    let call = request("/v1/rerank", &body, Some("request-id"));
    let answered = app.clone().oneshot(call).await.unwrap();
    let stamped = answered.headers().get("x-litellm-model-api-base");
    assert_eq!(stamped.unwrap().to_str().unwrap(), first_base);
    capture(first).await.unwrap();
    let second = live.upstream(DEEPINFRA_API_BASE, DEEPINFRA_REPLY).await;
    let second_base = format!("http://{}", second.address);
    let again = request("/v1/rerank", &body, Some("request-id"));
    let changed = app.oneshot(again).await.unwrap();
    let restamped = changed.headers().get("x-litellm-model-api-base");
    assert_eq!(restamped.unwrap().to_str().unwrap(), second_base);
    capture(second).await.unwrap();
}
