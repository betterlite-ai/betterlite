#![cfg(test)]

mod conversion;

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::body::to_bytes;
use axum::extract::Extension;
use axum::http::{HeaderMap, StatusCode};
use betterlite_config::loader::ConfigLoader;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_models::decisions::Json;
use betterlite_server_base::auth_context::testing::master_caller;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use tower::ServiceExt as _;
use uuid::Uuid;

use super::together::decode_reply;
use crate::api::rerank_routes::routes;
use crate::api::rerank_routes::tests::{error_body, error_text, indices, request};
use crate::app::inference::evals::tests::capture;
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;
use crate::state::ServerState;

fn server() -> Arc<ServerState> {
    let environment = BTreeMap::from([
        (String::from("WATSONX_TOKEN"), String::from("envtoken")),
        (
            String::from("LITELLM_DETAILED_TIMING"),
            String::from("true"),
        ),
    ]);
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load("model_list: []\n")
    .expect("the config loads");
    let executor =
        chat_executor(&config, &environment, StdRng::seed_from_u64(3)).expect("the executor");
    let shared_state = shared(
        Arc::clone(&executor.model_cost),
        executor.client.clone(),
        environment.clone(),
    )
    .expect("the shared state");
    // the rerank reads its names from the live map, which the test state leaves empty
    *shared_state
        .live_secrets
        .environment
        .try_lock()
        .expect("no read holds the live map yet") = environment;
    Arc::new(ServerState::new(
        &config,
        Arc::new(executor),
        Arc::new(shared_state),
    ))
}

fn assert_timing(headers: &HeaderMap, timed: bool) {
    assert_eq!(
        headers.contains_key("x-litellm-overhead-duration-ms"),
        timed
    );
    assert_eq!(headers.contains_key("x-litellm-timing-llm-api-ms"), timed);
}

#[tokio::test]
async fn watsonx_route_reaches_the_rerank_upstream() {
    let answer = reply(
        "200 OK",
        &[("content-type", "application/json")],
        r#"{"id":"rerank-fixed","results":[{"index":1,"score":0.2,"input":{"text":"b"}},{"index":0,"score":0.9,"input":"a"}],"input_token_count":7}"#,
    );
    let serving = serve(answer, Duration::ZERO).expect("the fixture serves");
    let base = format!("http://{}", serving.address);
    let body = format!(
        r#"{{"model":"watsonx/cross-encoder/ms-marco-minilm-l-12-v2","api_base":"{base}","api_key":"sk-test","query":"q","documents":["a","b"],"top_n":1,"return_documents":true,"max_tokens_per_doc":16,"project_id":"p-1"}}"#
    );
    let response = routes(&server(), None)
        .layer(Extension(master_caller()))
        .oneshot(request("/v1/rerank", &body, Some("request-id")))
        .await
        .expect("the route answers");
    // the token fetch and the post share one provider send, and that send is the provider time the overhead leaves out
    assert_timing(response.headers(), true);
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), 0x0010_0000)
        .await
        .expect("the body reads");
    assert_eq!(status, 200);
    assert_eq!(indices(&bytes), vec![1, 0]);
    let sent = capture(serving).await.expect("the upstream request");
    assert!(
        sent.line
            .starts_with("POST /ml/v1/text/rerank?version=2024-03-13 "),
        "{}",
        sent.line
    );
    assert!(
        sent.head
            .to_lowercase()
            .contains("authorization: bearer envtoken"),
        "{}",
        sent.head
    );
}

#[tokio::test]
async fn together_route_uses_its_wire_contract() {
    let answer = reply(
        "200 OK",
        &[("content-type", "application/json")],
        r#"{"id":"fixed","usage":{"total_tokens":18,"input_tokens":16},"results":[{"index":1,"relevance_score":0.4,"document":{"text":"b"}},{"index":0,"relevance_score":0.2}]}"#,
    );
    let serving = serve(answer, Duration::ZERO).unwrap();
    let base = format!("http://{}", serving.address);
    let body = format!(
        r#"{{"model":"together_ai/Salesforce/Llama-Rank-V1","api_base":"{base}/v1///","api_key":"sk-together","query":"q","documents":["a","b"],"top_n":0,"rank_fields":["title"],"return_documents":false,"max_tokens_per_doc":16,"instruction":"rank by title"}}"#
    );
    let response = routes(&server(), None)
        .layer(Extension(master_caller()))
        .oneshot(request("/v2/rerank", &body, None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    // Together's own handler posts without a logging object, so no provider time and no overhead go out
    assert_timing(response.headers(), false);
    let bytes = to_bytes(response.into_body(), 0x0010_0000).await.unwrap();
    let actual: Json = serde_json::from_slice(&bytes).unwrap();
    let expected: Json = serde_json::from_str(
        r#"{"id":"fixed","meta":{"billed_units":{"total_tokens":18},"tokens":{"input_tokens":16}},"results":[{"index":1,"relevance_score":0.4,"document":{"text":"b"}},{"index":0,"relevance_score":0.2}]}"#,
    )
    .unwrap();
    assert_eq!(actual, expected);
    let sent = capture(serving).await.unwrap();
    assert_eq!(sent.line, "POST /v1/rerank HTTP/1.1");
    let headers = sent.head.to_ascii_lowercase();
    assert!(headers.contains("authorization: bearer sk-together\r\n"));
    assert!(headers.contains("content-type: application/json\r\n"));
    assert!(headers.contains("accept: application/json\r\n"));
    let sent_body: Json = serde_json::from_str(&sent.body).unwrap();
    let expected_body: Json = serde_json::from_str(
        r#"{"model":"Salesforce/Llama-Rank-V1","query":"q","documents":["a","b"],"top_n":0,"rank_fields":["title"],"return_documents":false}"#,
    )
    .unwrap();
    assert_eq!(sent_body, expected_body);
}

#[rstest]
#[case::created("201 Created", StatusCode::INTERNAL_SERVER_ERROR)]
#[case::unauthorized("401 Unauthorized", StatusCode::UNAUTHORIZED)]
#[tokio::test]
async fn together_route_requires_upstream_ok(#[case] status: &str, #[case] expected: StatusCode) {
    let answer = reply(
        status,
        &[("content-type", "application/json")],
        r#"{"id":"fixed","results":[]}"#,
    );
    let serving = serve(answer, Duration::ZERO).unwrap();
    let base = format!("http://{}", serving.address);
    let body = format!(
        r#"{{"model":"together_ai/Salesforce/Llama-Rank-V1","api_base":"{base}","api_key":"sk-together","query":"q","documents":["a"]}}"#
    );
    let response = routes(&server(), None)
        .layer(Extension(master_caller()))
        .oneshot(request("/rerank", &body, None))
        .await
        .unwrap();
    assert_eq!(response.status(), expected);
    let sent = capture(serving).await.unwrap();
    assert_eq!(sent.line, "POST /rerank HTTP/1.1");
}

#[tokio::test]
async fn together_route_rejects_max_chunks_before_transport() {
    let serving = serve(reply("200 OK", &[], "{}"), Duration::ZERO).unwrap();
    let base = format!("http://{}", serving.address);
    let body = format!(
        r#"{{"model":"together_ai/Salesforce/Llama-Rank-V1","api_base":"{base}","api_key":"sk-together","query":"q","documents":["a"],"max_chunks_per_doc":0}}"#
    );
    let response = routes(&server(), None)
        .layer(Extension(master_caller()))
        .oneshot(request("/rerank", &body, None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let bytes = to_bytes(response.into_body(), 0x0010_0000).await.unwrap();
    let error = error_body(&bytes);
    assert_eq!(error_text(&error, "code"), "400");
    assert!(error_text(&error, "message").contains("max_chunks_per_doc"));
    assert!(matches!(
        capture(serving).await,
        Err(FixtureError::NoRequest)
    ));
}

#[rstest]
fn replays_the_together_rerank_reply_corpus(
    #[files("fuzz/corpus/together_rerank_reply/*")] path: PathBuf,
) {
    let bytes = fs::read(&path).unwrap();
    let outcome = decode_reply(&bytes, &Uuid::nil);
    match path.file_name().unwrap().as_encoded_bytes() {
        name if name.starts_with(b"valid-") => assert!(outcome.unwrap().results.is_some()),
        name if name.starts_with(b"invalid-") => {
            outcome.unwrap_err();
        }
        // Fuzzer-generated seeds are replayed for panic coverage.
        _ => drop(outcome),
    }
}
