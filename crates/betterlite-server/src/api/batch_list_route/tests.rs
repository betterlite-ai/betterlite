#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderMap, HeaderValue, Request, StatusCode};
use axum::response::IntoResponse as _;
use axum::routing::any;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::auth_model_patterns::grant::ModelGrantPattern;
use betterlite_config::loader::ConfigLoader;
use betterlite_core::api::batch_list_route::BatchListQuery;
use betterlite_core::api::batch_list_route::BatchListRouteError;
use betterlite_core::api::batch_list_route::limit::BatchListLimitError;
use betterlite_core::api::request_body::RequestBodyError;
use betterlite_error::proxy_error_types::ModelAccessObject;
use betterlite_models::decisions::Json as ProjectedJson;
use betterlite_openai::batches::records::BatchObject;
use rstest::rstest;
use tokio::net::TcpListener;
use tower::ServiceExt as _;

use crate::routes;
use crate::routes::tests::state_for;

const PAGE: &str = r#"{"object":"list","data":[{"id":"batch_abc","object":"batch","status":"completed","endpoint":"/v1/chat/completions","input_file_id":"file_in","completion_window":"24h","created_at":1700000000,"output_file_id":"file_out","error_file_id":""}],"first_id":"batch_abc","last_id":"batch_abc","has_more":false}"#;

#[derive(serde::Deserialize)]
struct PageResponse {
    data: Vec<BatchObject>,
    has_more: bool,
}

fn configured_application() -> Router {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings:\n  master_key: batch-list-test-key\n")
    .expect("the test config loads");
    routes::router(
        state_for(&config),
        Arc::new(AtomicBool::new(false)),
        Router::new(),
        Router::new(),
    )
}

fn authenticated_request(path: &str) -> Request<Body> {
    Request::get(path)
        .header("authorization", "Bearer batch-list-test-key")
        .body(Body::empty())
        .expect("the request builds")
}

#[tokio::test]
async fn batch_list_provider_page() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("the upstream listener binds");
    let address = listener.local_addr().expect("the listener has an address");
    let captured = Arc::new(Mutex::new(None));
    let upstream_capture = Arc::clone(&captured);
    let upstream = Router::new().route(
        "/v1/batches",
        any(move |request: Request<Body>| {
            let captured = Arc::clone(&upstream_capture);
            async move {
                let query = request.uri().query().unwrap_or_default().to_owned();
                let authorization = request
                    .headers()
                    .get("authorization")
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or_default()
                    .to_owned();
                *captured.lock().expect("the capture lock is available") =
                    Some((query, authorization));
                (StatusCode::OK, [(CONTENT_TYPE, "application/json")], PAGE).into_response()
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, upstream).await });
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&format!(
        "general_settings:\n  master_key: batch-list-test-key\nmodel_list:\n  - model_name: list-model\n    litellm_params:\n      model: openai/gpt-4o\n      api_base: http://{address}/v1\n      api_key: sk-batch-list\n"
    ))
    .expect("the provider config loads");
    let response = routes::router(
        state_for(&config),
        Arc::new(AtomicBool::new(false)),
        Router::new(),
        Router::new(),
    )
    .oneshot(
        Request::get("/v1/batches?after=batch_previous&limit=7")
            .header("authorization", "Bearer batch-list-test-key")
            .body(Body::from(r#"{"model":"list-model"}"#))
            .expect("the request builds"),
    )
    .await
    .expect("the route answers");
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), 4096)
        .await
        .expect("the response body is bounded");
    let page: PageResponse = serde_json::from_slice(&body).expect("the page decodes");
    assert_eq!(page.data.len(), 1);
    assert_ne!(page.data[0].id, "batch_abc");
    assert!(!page.has_more);
    let captured = captured.lock().expect("the capture lock is available");
    let (query, authorization) = captured
        .as_ref()
        .expect("the provider request was captured");
    assert!(query.contains("after=batch_previous"));
    assert!(query.contains("limit=7"));
    assert_eq!(authorization, "Bearer sk-batch-list");
    server.abort();
}

#[tokio::test]
async fn target_model_names_merge_all_deployments_without_encoding_ids() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("the upstream listener binds");
    let address = listener.local_addr().expect("the listener has an address");
    let requests = Arc::new(AtomicUsize::new(0));
    let upstream_requests = Arc::clone(&requests);
    let upstream = Router::new().route(
        "/v1/batches",
        any(move |_request: Request<Body>| {
            let requests = Arc::clone(&upstream_requests);
            async move {
                let page = if requests.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                    r#"{"object":"list","data":[{"id":"batch_abc","object":"batch","status":"completed","endpoint":"/v1/chat/completions","input_file_id":"file_in","completion_window":"24h","created_at":1700000000}],"first_id":"batch_abc","last_id":"batch_abc","has_more":false}"#
                } else {
                    r#"{"object":"list","data":[{"id":"batch_xyz","object":"batch","status":"completed","endpoint":"/v1/chat/completions","input_file_id":"file_in","completion_window":"24h","created_at":1700000001}],"first_id":"batch_xyz","last_id":"batch_xyz","has_more":true}"#
                };
                (StatusCode::OK, [(CONTENT_TYPE, "application/json")], page).into_response()
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, upstream).await });
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&format!(
        "general_settings:\n  master_key: batch-list-test-key\nmodel_list:\n  - model_name: list-model\n    litellm_params:\n      model: openai/gpt-4o\n      api_base: http://{address}/v1\n      api_key: sk-batch-one\n  - model_name: list-model\n    litellm_params:\n      model: openai/gpt-4o\n      api_base: http://{address}/v1\n      api_key: sk-batch-two\n"
    ))
    .expect("the provider config loads");
    let response = routes::router(
        state_for(&config),
        Arc::new(AtomicBool::new(false)),
        Router::new(),
        Router::new(),
    )
    .oneshot(
        Request::get("/v1/batches")
            .header("authorization", "Bearer batch-list-test-key")
            .header(CONTENT_TYPE, "application/json")
            .body(Body::from(
                r#"{"target_model_names":"list-model,ignored-model"}"#,
            ))
            .expect("the request builds"),
    )
    .await
    .expect("the route answers");
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), 4096)
        .await
        .expect("the response body is bounded");
    let page: PageResponse = serde_json::from_slice(&body).expect("the page decodes");
    let ids: Vec<&str> = page.data.iter().map(|batch| batch.id.as_str()).collect();
    assert_eq!(ids, ["batch_abc", "batch_xyz"]);
    assert!(page.has_more);
    assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 2);
    server.abort();
}

#[test]
fn batch_list_query_projection_reads_model_and_pagination() {
    let query = super::request::query_params(Some(
        "model=list-model&provider=azure&after=batch_1&limit=7",
    ))
    .expect("the query decodes");
    assert_eq!(
        query,
        BatchListQuery {
            model: Some(String::from("list-model")),
            provider: Some(String::from("azure")),
            after: Some(String::from("batch_1")),
            limit: Some(7),
            ..BatchListQuery::default()
        }
    );
}

#[test]
fn batch_list_header_projection_reads_model_header() {
    let mut headers = HeaderMap::new();
    headers.insert("x-litellm-model", HeaderValue::from_static("header-model"));
    assert_eq!(
        super::request::header_text(&headers, "x-litellm-model"),
        Some(String::from("header-model"))
    );
}

#[tokio::test]
async fn batch_list_body_projection_reads_model() {
    let configuration = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings:\n  master_key: batch-list-test-key\n")
    .expect("the test config loads");
    let server = state_for(&configuration);
    let state = super::BatchListRouteState::new(&server);
    let body = super::request::request_body(
        &state,
        Request::post("/v1/batches")
            .body(Body::from(r#"{"model":"body-model"}"#))
            .expect("the request builds"),
    )
    .await
    .expect("the body decodes");
    assert_eq!(
        body.get("model"),
        Some(&ProjectedJson::Text(String::from("body-model")))
    );
}

#[rstest]
#[case::bare("/batches")]
#[case::v1("/v1/batches")]
#[case::provider("/openai/v1/batches")]
#[tokio::test]
async fn route_aliases(#[case] path: &str) {
    let response = configured_application()
        .oneshot(authenticated_request(path))
        .await
        .expect("the route answers");
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = to_bytes(response.into_body(), 4096)
        .await
        .expect("the response body is bounded");
    assert!(
        std::str::from_utf8(&body)
            .expect("the body is UTF-8")
            .contains("No LLM router")
    );
    let envelope: serde_json::Value =
        serde_json::from_slice(&body).expect("the error envelope decodes");
    assert_eq!(envelope["error"]["param"], serde_json::Value::Null);
    assert_eq!(envelope["error"]["code"], "500");
}

#[rstest]
#[case::bare("/batches")]
#[case::v1("/v1/batches")]
#[case::provider("/openai/v1/batches")]
#[tokio::test]
async fn auth_missing(#[case] path: &str) {
    let response = configured_application()
        .oneshot(
            Request::get(path)
                .body(Body::empty())
                .expect("the request builds"),
        )
        .await
        .expect("the route answers");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let body = to_bytes(response.into_body(), 4096)
        .await
        .expect("the response body is bounded");
    let error = std::str::from_utf8(&body).expect("the body is UTF-8");
    assert!(error.contains("\"type\":\"auth_error\""));
    assert!(error.contains("\"code\":\"401\""));
    assert!(error.contains("\"param\":\"None\""));
}

#[tokio::test]
async fn auth_invalid() {
    let request = Request::get("/v1/batches")
        .header("authorization", "Bearer not-the-master")
        .body(Body::empty())
        .expect("the request builds");
    let response = configured_application()
        .oneshot(request)
        .await
        .expect("the route answers");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn batch_list_error_envelopes_keep_status_and_nullable_fields() {
    let response = super::response::no_router_failure();
    let (status, body) = response_json(response).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body["error"]["type"], "internal_server_error");
    assert_eq!(body["error"]["param"], serde_json::Value::Null);
    assert_eq!(body["error"]["code"], "500");

    let error = BatchListRouteError::FieldType {
        field: "model",
        expected: "a string",
    };
    let (status, body) = response_json(super::response::typed_input_failure(&error)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["detail"][0]["loc"][1], "model");

    let (status, body) = response_json(super::response::body_failure(
        &RequestBodyError::InvalidJson,
    ))
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["type"], "invalid_request_error");
    assert_eq!(body["error"]["param"], "request_body");
    assert_eq!(body["error"]["code"], "400");

    let (status, body) = response_json(super::response::model_failure(
        "missing-model",
        super::response::ModelFailure::NotFound,
    ))
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["type"], "internal_server_error");
    assert_eq!(body["error"]["param"], serde_json::Value::Null);
    assert_eq!(body["error"]["code"], "400");

    let (status, body) = response_json(super::response::limit_failure(
        &BatchListLimitError::BelowMinimum { limit: -1 },
    ))
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["param"], "limit");

    let provider_error = super::transport::ProviderError::OpenAi(
        betterlite_openai::batches::error::BatchesError::Sdk {
            source: betterlite_openai::batches::error::SdkError::Status {
                status: 401,
                error_type: Some(String::from("auth_error")),
                param: Some(String::from("api_key")),
                code: Some(String::from("invalid_api_key")),
                message: String::from("provider rejected the key"),
            },
        },
    );
    let (status, body) = response_json(super::transport::failure_response(provider_error)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"]["type"], "internal_server_error");
    assert_eq!(body["error"]["param"], serde_json::Value::Null);
    assert_eq!(body["error"]["code"], "401");
}

#[tokio::test]
async fn batch_list_model_grant_denial_is_forbidden() {
    let principal = serde_json::from_str::<Principal>(
        r#"{"principal_type":"human","subject":"caller","auth_method":"api_key"}"#,
    )
    .expect("the principal decodes");
    let caller = crate::auth::auth_identity::AuthContext { principal };
    let rule = super::ModelPatternRule {
        object: ModelAccessObject::Key,
        grant: ModelGrantPattern {
            models: vec![String::from("allowed-model")],
            team_model_aliases: BTreeMap::new(),
            key_model_aliases: BTreeMap::new(),
            team_id: None,
        },
        view: None,
        provider: None,
        global_model_aliases: BTreeMap::new(),
    };
    let Some(response) =
        super::authorize_model(Some(caller), Arc::new(rule), 100, "forbidden-model")
    else {
        panic!("a model outside the key grant is denied");
    };
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

async fn response_json(response: axum::response::Response) -> (StatusCode, serde_json::Value) {
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 4096)
        .await
        .expect("the response body is bounded");
    let body = serde_json::from_slice(&bytes).expect("the response JSON decodes");
    (status, body)
}
