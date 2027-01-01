use super::{
    Body, Request, Router, StatusCode, header, master_key_config, mount_public, register,
    state_for, text,
};
use axum::http::Method;
use rstest::rstest;
use tower::ServiceExt as _;

#[rstest]
#[case::authorize(
    Method::GET,
    "/mcp/authorize",
    "",
    StatusCode::UNPROCESSABLE_ENTITY,
    "redirect_uri"
)]
#[case::token(
    Method::POST,
    "/mcp/token",
    "grant_type=authorization_code",
    StatusCode::UNPROCESSABLE_ENTITY,
    "client_id"
)]
#[case::register(
    Method::POST,
    "/mcp/register",
    r#"{"client_name":3}"#,
    StatusCode::BAD_REQUEST,
    "client_name"
)]
#[tokio::test]
async fn named_oauth_routes(
    #[case] method: Method,
    #[case] path: &str,
    #[case] body: &'static str,
    #[case] expected: StatusCode,
    #[case] field: &str,
) {
    let state = state_for(&master_key_config());
    let server = serde_json::from_str(
        r#"{
        "server_id":"inventory","name":"mcp","server_name":"mcp","transport":"http",
        "url":"https://test.invalid/mcp","auth_type":"oauth2","available_on_public_internet":true,
        "authorization_url":"https://idp.invalid/authorize","token_url":"https://idp.invalid/token"
    }"#,
    )
    .unwrap();
    register(&state, server).await;
    let app = mount_public(Router::new(), &state);
    let content_type = if path == "/mcp/token" {
        "application/x-www-form-urlencoded"
    } else {
        "application/json"
    };
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, "gateway.example")
        .header(header::CONTENT_TYPE, content_type)
        .body(Body::from(body))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), expected);
    assert!(text(response).await.contains(field));
}

#[rstest]
#[case::authorize(Method::POST, "/mcp/authorize")]
#[case::token(Method::GET, "/mcp/token")]
#[case::register(Method::DELETE, "/mcp/register")]
#[case::head(Method::HEAD, "/mcp/authorize")]
#[tokio::test]
async fn other_methods_use_transport(#[case] method: Method, #[case] path: &str) {
    let state = state_for(&master_key_config());
    let app = mount_public(Router::new(), &state);
    let request = Request::builder()
        .method(&method)
        .uri(path)
        .header("mcp-protocol-version", "1999-01-01")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    if method != Method::HEAD {
        assert!(
            text(response)
                .await
                .contains("Unsupported MCP-Protocol-Version")
        );
    }
}
