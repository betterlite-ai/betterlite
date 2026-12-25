use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::Request;
use axum::http::StatusCode;
use axum::http::header::ALLOW;
use axum::response::Response;
use tower::ServiceExt as _;

use crate::app::pass_through::mount;
use crate::passthrough::route_registration::{PassthroughParams, RouteSpec, add_exact_path_route};
use crate::routes::tests::{empty_config, router, state_for};
use crate::state::ServerState;

const NOT_FOUND: &str = r#"{"detail":"Not Found"}"#;

fn get(uri: &str) -> Request {
    Request::builder()
        .method("GET")
        .uri(uri)
        .body(Body::empty())
        .unwrap()
}

async fn body_text(response: Response) -> String {
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

// a POST-only configured endpoint, written into the process route table as B3616's install writes it
fn install_post_relay(state: &ServerState) {
    let params = PassthroughParams {
        target: "http://127.0.0.1:1/v1".to_owned(),
        custom_headers: None,
        forward_headers: None,
        merge_query_params: None,
        default_query_params: None,
        cost_per_request: None,
        guardrails: None,
        timeout: None,
        config_file_path: None,
    };
    let methods = vec!["POST".to_owned()];
    let spec = RouteSpec {
        endpoint_id: "relay",
        path: "/relay",
        methods: &methods,
        auth: false,
        params: &params,
    };
    add_exact_path_route(&state.shared.config_sync.pass_through.routes, &spec, None);
}

#[tokio::test]
async fn the_app_with_every_family_stub_answers_an_unknown_path_not_found() {
    let application = router(state_for(&empty_config()), Router::new(), Router::new());
    let response = application.oneshot(get("/no/such/route")).await.unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(body_text(response).await, NOT_FOUND);
}

#[tokio::test]
async fn the_mount_serves_a_configured_endpoint_through_its_fallback() {
    let state = state_for(&empty_config());
    let mounted = mount(Router::new(), &state);
    install_post_relay(&state);
    let response = mounted.oneshot(get("/relay")).await.unwrap();
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(response.headers().get(ALLOW).unwrap(), "POST");
}

#[tokio::test]
async fn the_mounted_fallback_answers_a_miss_with_the_not_found_body() {
    let state = state_for(&empty_config());
    let mounted = mount(Router::new(), &state);
    let response = mounted.oneshot(get("/missing")).await.unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(body_text(response).await, NOT_FOUND);
}
