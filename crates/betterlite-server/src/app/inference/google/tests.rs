#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::header::{ALLOW, AUTHORIZATION, CONTENT_TYPE};
use axum::http::{HeaderValue, Method, Request, StatusCode};
use betterlite_config::loader::ConfigLoader;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use rstest::rstest;
use serde::Deserialize;
use tower::ServiceExt as _;

use super::mount;
use crate::api::agents::collection_routes::AGENTS_PATH;
use crate::app::inference::router_calls::router_calls;
use crate::app::inference::router_completion::tests::install_router;
use crate::routes::key_auth::with_key_auth;
use crate::routes::tests::{router, state_for};
use crate::state::ServerState;

const CONFIG: &str = "general_settings:
  master_key: sk-master
model_list:
  - model_name: gemini-2.0-flash
    litellm_params:
      model: gemini/gemini-2.0-flash
      api_key: studio-key
";
const AGENT_LIST: &str = r#"{"agents":[{"name":"agents/agent-1"}],"nextPageToken":"page-2"}"#;

#[derive(Deserialize)]
struct DetailBody {
    detail: String,
}

#[derive(Deserialize)]
struct ModelObject {
    id: String,
    owned_by: String,
}

#[derive(Deserialize)]
struct AgentList {
    agents: Vec<AgentName>,
    next_page_token: String,
}

#[derive(Deserialize)]
struct AgentName {
    name: String,
}

fn server(lookup: BTreeMap<String, String>) -> Arc<ServerState> {
    let loader = ConfigLoader { lookup };
    state_for(&loader.load(CONFIG).unwrap())
}

// google::mount alone on an empty router, behind the key check routes::router puts around it
fn google_router(state: &Arc<ServerState>) -> Router {
    let calls = router_calls(state).unwrap();
    with_key_auth(mount(Router::new(), state, &calls), state)
}

#[rstest]
#[case::v1beta_generate("/v1beta/models/gemini-2.0-flash:generateContent")]
#[case::v1beta_stream("/v1beta/models/gemini-2.0-flash:streamGenerateContent")]
#[case::v1beta_count("/v1beta/models/gemini-2.0-flash:countTokens")]
#[case::unversioned_generate("/models/gemini-2.0-flash:generateContent")]
#[case::unversioned_slashed_name("/models/publishers/google/gemini-2.0-flash:countTokens")]
#[tokio::test]
async fn a_genai_route_without_a_key_is_the_auth_401(#[case] path: &str) {
    let request = Request::post(path)
        .header(CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"contents":[]}"#))
        .unwrap();
    let response = google_router(&server(BTreeMap::new()))
        .oneshot(request)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn the_model_info_route_still_answers_beside_the_unversioned_prefix() {
    let request = Request::get("/models/gemini-2.0-flash")
        .header(AUTHORIZATION, "Bearer sk-master")
        .body(Body::empty())
        .unwrap();
    let state = server(BTreeMap::new());
    assert!(install_router(&state, false));
    let response = router(state, Router::new(), Router::new())
        .oneshot(request)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let model: ModelObject = serde_json::from_slice(&body).unwrap();
    assert_eq!(model.id, "gemini-2.0-flash");
    assert_eq!(model.owned_by, "gemini");
}

// LiteLLM's GET /models/{model_id} meets a lone segment first, so a POST without a generate suffix or another method is its 405
#[rstest]
#[case::post_without_operation(Method::POST)]
#[case::put(Method::PUT)]
#[case::delete(Method::DELETE)]
#[tokio::test]
async fn another_method_on_the_model_info_path_is_its_405(#[case] method: Method) {
    let request = Request::builder()
        .method(method)
        .uri("/models/gemini-2.0-flash")
        .header(AUTHORIZATION, "Bearer sk-master")
        .header(CONTENT_TYPE, "application/json")
        .body(Body::from("{}"))
        .unwrap();
    let response = google_router(&server(BTreeMap::new()))
        .oneshot(request)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(
        response.headers().get(ALLOW),
        Some(&HeaderValue::from_static("GET"))
    );
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let answer: DetailBody = serde_json::from_slice(&body).unwrap();
    assert_eq!(answer.detail, "Method Not Allowed");
}

// GEMINI_API_BASE points the agent calls at the mock Studio upstream, so the list answer proves the handler ran
#[tokio::test]
async fn the_agent_list_with_the_master_key_reaches_the_handler() {
    let gemini = serve(
        reply(
            "200 OK",
            &[("content-type", "application/json")],
            AGENT_LIST,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let state = server(BTreeMap::from([
        (
            "GEMINI_API_BASE".to_owned(),
            format!("http://{}", gemini.address),
        ),
        ("GEMINI_API_KEY".to_owned(), "studio-key".to_owned()),
    ]));
    assert!(install_router(&state, false));
    let request = Request::get(AGENTS_PATH)
        .header(AUTHORIZATION, "Bearer sk-master")
        .body(Body::empty())
        .unwrap();
    let response = google_router(&state).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let listed: AgentList = serde_json::from_slice(&body).unwrap();
    let names: Vec<&str> = listed
        .agents
        .iter()
        .map(|agent| agent.name.as_str())
        .collect();
    assert_eq!(names, ["agents/agent-1"]);
    assert_eq!(listed.next_page_token, "page-2");
    let sent = gemini.finish().unwrap();
    assert!(sent.line.starts_with("GET /v1beta/agents"), "{}", sent.line);
}
