use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::body::to_bytes;
use axum::extract::Extension;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_core::api::request_destination::RequestData;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_provider::api::rerank_contracts::HeaderMap;
use betterlite_server_base::auth_context::testing::master_caller;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use secrecy::ExposeSecret as _;
use tower::ServiceExt as _;

use crate::api::rerank_routes::operations::hosted::text_headers;
use crate::api::rerank_routes::routes;
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;
use crate::state::ServerState;
use crate::state::shared::Shared;

use super::{error_body, error_param_is_null, error_text, indices, request};

pub(super) const UPSTREAM: &str = r#"{"id":"provider-id","results":[{"index":1,"relevance_score":0.2,"document":{"text":"b"}},{"index":0,"relevance_score":0.9}],"usage":{"total_tokens":5}}"#;

pub(super) fn loaded(source: &str) -> (Config, ChatExecutor, Shared) {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(source)
    .expect("the config loads");
    let executor =
        chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(3)).expect("the executor");
    let shared_state = shared(
        Arc::clone(&executor.model_cost),
        executor.client.clone(),
        BTreeMap::new(),
    )
    .expect("the shared state");
    (config, executor, shared_state)
}

pub(super) fn server(source: &str) -> Arc<ServerState> {
    let (config, executor, shared_state) = loaded(source);
    // the test state skips the lifespan's env_overlay, so the config's variables go into the map the live reads see
    shared_state
        .live_secrets
        .environment
        .try_lock()
        .expect("no read holds the live map yet")
        .extend(
            config
                .environment_variables
                .iter()
                .filter_map(|(name, value)| {
                    value
                        .as_ref()
                        .map(|secret| (name.clone(), secret.expose_secret().to_owned()))
                }),
        );
    Arc::new(ServerState::new(
        &config,
        Arc::new(executor),
        Arc::new(shared_state),
    ))
}

pub(super) async fn send(source: &str, body: &str) -> (u16, Vec<u8>) {
    let response = routes(&server(source), None)
        .layer(Extension(master_caller()))
        .oneshot(request("/v1/rerank", body, Some("request-id")))
        .await
        .expect("the route answers");
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), 0x0010_0000)
        .await
        .expect("the body reads");
    (status, bytes.to_vec())
}

#[tokio::test]
async fn hosted_vllm_reaches_the_upstream_and_decodes_the_reply() {
    let answer = reply("200 OK", &[("content-type", "application/json")], UPSTREAM);
    let serving = serve(answer, Duration::ZERO).expect("the fixture serves");
    let base = format!("http://{}/v1/rerank", serving.address);
    let body = format!(
        r#"{{"model":"hosted_vllm/rerank-model","query":"q","documents":["a","b"],"api_base":"{base}"}}"#
    );
    let (status, bytes) = send("model_list: []\n", &body).await;
    assert_eq!(status, 200, "{:?}", error_body(&bytes));
    assert_eq!(indices(&bytes), vec![1, 0]);

    let sent = serving.finish().expect("the upstream request");
    assert!(sent.line.starts_with("POST /rerank "), "{}", sent.line);
    let head = sent.head.to_lowercase();
    assert!(
        head.contains("content-type: application/json"),
        "{}",
        sent.head
    );
    let upstream: RequestData = serde_json::from_str(&sent.body).expect("the provider body");
    assert_eq!(
        upstream.get("model"),
        Some(&Json::Text(String::from("rerank-model")))
    );
    assert!(
        upstream.get("top_n").is_none(),
        "null options stay off the wire"
    );
    assert!(upstream.get("truncation_side").is_none());
}

#[tokio::test]
async fn invalid_truncation_side_answers_400_without_an_upstream_request() {
    let serving = serve(reply("200 OK", &[], "{}"), Duration::ZERO).expect("the fixture serves");
    let base = format!("http://{}/v1/rerank", serving.address);
    let body = format!(
        r#"{{"model":"hosted_vllm/rerank-model","query":"q","documents":["a"],"api_base":"{base}","truncation_side":"middle"}}"#
    );
    let (status, bytes) = send("model_list: []\n", &body).await;
    assert_eq!(status, 400);
    let error = error_body(&bytes);
    assert_eq!(error_text(&error, "type"), "invalid_request_error");
    assert!(error_param_is_null(&error));
    assert_eq!(error_text(&error, "code"), "400");
    assert!(matches!(serving.finish(), Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn hosted_vllm_reads_the_base_from_the_config_environment() {
    let answer = reply("200 OK", &[("content-type", "application/json")], UPSTREAM);
    let serving = serve(answer, Duration::ZERO).expect("the fixture serves");
    let source = format!(
        "model_list: []\nenvironment_variables:\n  HOSTED_VLLM_API_BASE: \"http://{}\"\n",
        serving.address
    );
    let body = r#"{"model":"hosted_vllm/rerank-model","query":"q","documents":["a","b"]}"#;
    let (status, bytes) = send(&source, body).await;
    assert_eq!(status, 200, "{:?}", error_body(&bytes));
    assert_eq!(indices(&bytes), vec![1, 0]);
    let sent = serving.finish().expect("the upstream request");
    assert!(sent.line.starts_with("POST /rerank "), "{}", sent.line);
}

#[test]
fn the_error_headers_keep_only_text_values() {
    let headers = HeaderMap::from([
        (String::from("x-text"), Json::Text(String::from("one"))),
        (String::from("x-null"), Json::Null),
    ]);
    assert_eq!(
        text_headers(&headers),
        BTreeMap::from([(String::from("x-text"), String::from("one"))])
    );
}
