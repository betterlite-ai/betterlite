#![cfg(test)]

use std::collections::BTreeMap;

use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::http::{Request, StatusCode, header};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use rstest::rstest;
use serde::Deserialize;
use tower::ServiceExt as _;

use crate::auth::route_match::admit;
use crate::routes;
use crate::routes::tests::state_for;

const MASTER: &str = "general_settings: {master_key: oracle-master}";
const CREATE: &str =
    r#"{"search_tool":{"search_tool_name":"web","litellm_params":{"search_provider":"tavily"}}}"#;
const CONNECTION: &str = r#"{"litellm_params":{"search_provider":""}}"#;

#[derive(Deserialize)]
struct DetailBody {
    detail: String,
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
struct Provider {
    provider_name: String,
    ui_friendly_name: String,
}

#[derive(Deserialize)]
struct ProvidersBody {
    providers: Vec<Provider>,
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
struct ConnectionAnswer {
    status: String,
    message: String,
    error_type: String,
}

fn config() -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(MASTER)
    .unwrap()
}

// the booted proxy router, so every call passes the route match and key checks first
fn booted() -> Router {
    routes::router(state_for(&config()), Router::new(), Router::new())
}

async fn call(method: &str, path: &str, body: &'static str, key: bool) -> (StatusCode, Bytes) {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::CONTENT_TYPE, "application/json");
    if key {
        request = request.header(header::AUTHORIZATION, "Bearer oracle-master");
    }
    let response = booted()
        .oneshot(request.body(Body::from(body)).unwrap())
        .await
        .unwrap();
    let status = response.status();
    (
        status,
        to_bytes(response.into_body(), usize::MAX).await.unwrap(),
    )
}

#[rstest]
#[case::list("GET", "/search_tools/list", "")]
#[case::create("POST", "/search_tools", CREATE)]
#[case::update("PUT", "/search_tools/tool-1", CREATE)]
#[case::delete("DELETE", "/search_tools/tool-1", "")]
#[case::info("GET", "/search_tools/tool-1", "")]
#[tokio::test]
async fn oneshot_table_routes_answer_500_without_a_database(
    #[case] method: &str,
    #[case] path: &str,
    #[case] body: &'static str,
) {
    assert!(admit(path, method).is_ok(), "{method} {path}");
    let (status, bytes) = call(method, path, body, true).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{method} {path}");
    let answer: DetailBody = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(answer.detail, "Prisma client not initialized");
}

#[rstest]
#[case::list("GET", "/search_tools/list", "")]
#[case::create("POST", "/search_tools", CREATE)]
#[case::info("GET", "/search_tools/tool-1", "")]
#[case::connection("POST", "/search_tools/test_connection", CONNECTION)]
#[case::providers("GET", "/search_tools/ui/available_providers", "")]
#[tokio::test]
async fn oneshot_search_tool_routes_need_a_key(
    #[case] method: &str,
    #[case] path: &str,
    #[case] body: &'static str,
) {
    let (status, _bytes) = call(method, path, body, false).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {path}");
}

// B048's registry: 18 of LiteLLM's 20 providers, in its enum order (docs/deviations/B8673.yaml)
#[tokio::test]
async fn oneshot_available_providers_names_the_registry_providers() {
    let path = "/search_tools/ui/available_providers";
    assert!(admit(path, "GET").is_ok());
    let (status, bytes) = call("GET", path, "", true).await;
    assert_eq!(status, StatusCode::OK);
    let answer: ProvidersBody = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(answer.providers.len(), 18);
    assert_eq!(
        answer.providers[1],
        Provider {
            provider_name: "tavily".to_owned(),
            ui_friendly_name: "Tavily".to_owned(),
        }
    );
}

#[tokio::test]
async fn oneshot_test_connection_without_a_provider_answers_an_error_status() {
    let path = "/search_tools/test_connection";
    assert!(admit(path, "POST").is_ok());
    let (status, bytes) = call("POST", path, CONNECTION, true).await;
    assert_eq!(status, StatusCode::OK);
    let answer: ConnectionAnswer = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        answer,
        ConnectionAnswer {
            status: "error".to_owned(),
            message: "400: search_provider is required in litellm_params".to_owned(),
            error_type: "HTTPException".to_owned(),
        }
    );
}

// the unmapped provider reaches asearch, whose BadRequest class (B3272's deviation) names the exception
#[tokio::test]
async fn oneshot_test_connection_names_the_exception_of_an_unmapped_provider() {
    let body = r#"{"litellm_params":{"search_provider":"nonesuch"}}"#;
    let (status, bytes) = call("POST", "/search_tools/test_connection", body, true).await;
    assert_eq!(status, StatusCode::OK);
    let answer: ConnectionAnswer = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(answer.status, "error");
    assert_eq!(answer.error_type, "BadRequestError");
}
