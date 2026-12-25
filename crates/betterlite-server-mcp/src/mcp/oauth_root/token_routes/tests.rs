#![cfg(test)]

use std::sync::Arc;

use axum::body::Body;
use axum::http::{HeaderValue, Request, StatusCode, header};
use betterlite_mcp::server_record::MCPServer;
use betterlite_models::decisions::Json;

use crate::mcp::dcr_flows::tests::testing::{SERVER, oauth_server, server_named};
use crate::mcp::oauth_root::tests::support::{
    Calls, FakeAuth, FakeFlows, call, denying, empty_post, fixture, form_post, no_signer, proxied,
    root, signed, trusted_proxy_settings, with_flows,
};
use crate::mcp::oauth_root::token_routes::{INTROSPECT_PATH, REVOKE_PATH, TOKEN_PATH};
use crate::mcp::oauth_routes::ports::FlowError;

const MISSING_BOTH_TOKEN: &str = r#"{"detail":[{"type":"missing","loc":["body","grant_type"],"msg":"Field required","input":null},{"type":"missing","loc":["body","client_id"],"msg":"Field required","input":null}]}"#;

const MISSING_CLIENT_ID: &str = r#"{"detail":[{"type":"missing","loc":["body","client_id"],"msg":"Field required","input":null}]}"#;

const MISSING_BOTH_REVOKE: &str = r#"{"detail":[{"type":"missing","loc":["body","token"],"msg":"Field required","input":null},{"type":"missing","loc":["body","client_id"],"msg":"Field required","input":null}]}"#;

const MISSING_TOKEN: &str =
    r#"{"detail":[{"type":"missing","loc":["body","token"],"msg":"Field required","input":null}]}"#;

const NO_MASTER_KEY: &str =
    r#"{"error":"server_error","error_description":"the gateway has no master key configured"}"#;

const SERVER_NOT_FOUND: &str = r#"{"detail":"MCP server not found"}"#;

const FULL_FORM: &str = "grant_type=authorization_code&code=up-1&redirect_uri=https://client.example/cb&client_id=client-1&client_secret=sec-1&code_verifier=ver-1&refresh_token=ref-1&scope=files:read";

const FULL_EXCHANGE: &str = "exchange server=test-oauth-1 grant=authorization_code code=Some(\"up-1\") redirect=Some(\"https://client.example/cb\") client=client-1 secret=Some(\"sec-1\") verifier=Some(\"ver-1\") refresh=Some(\"ref-1\") scope=Some(\"files:read\") auth_method=None";

const REFRESH_EXCHANGE: &str = "exchange server=test-oauth-1 grant=refresh_token code=None redirect=None client=client-1 secret=None verifier=None refresh=Some(\"r1\") scope=None auth_method=None";

const ID_EXCHANGE: &str = "exchange server=server-id-2 grant=authorization_code code=None redirect=None client=server-id-2 secret=None verifier=None refresh=None scope=None auth_method=None";

const GATEWAY_CLIENT_EXCHANGE: &str = "exchange server=test-oauth-1 grant=authorization_code code=None redirect=None client=llm_dcrc_abc secret=None verifier=None refresh=None scope=None auth_method=None";

const QUERY_SELECTED_EXCHANGE: &str = "exchange server=server-id-1 grant=authorization_code code=None redirect=None client=client-1 secret=None verifier=None refresh=None scope=None auth_method=None";

const QUERY_GATEWAY_EXCHANGE: &str = "exchange server=server-id-1 grant=authorization_code code=None redirect=None client=llm_dcrc_abc secret=None verifier=None refresh=None scope=None auth_method=None";

const PATH_WINS_EXCHANGE: &str = "exchange server=server-id-2 grant=authorization_code code=None redirect=None client=client-1 secret=None verifier=None refresh=None scope=None auth_method=None";

fn two_oauth_servers() -> Vec<MCPServer> {
    vec![
        server_named("server-id-1", "named-1", r#","auth_type":"oauth2""#),
        server_named("server-id-2", "named-2", r#","auth_type":"oauth2""#),
    ]
}

fn named_token_uri() -> String {
    format!("/{SERVER}/token")
}

#[tokio::test]
async fn the_token_form_requires_grant_type_and_client_id() {
    let app = fixture(vec![], no_signer());
    let reply = call(&app.router, empty_post(TOKEN_PATH)).await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(reply.body, MISSING_BOTH_TOKEN);
    assert!(app.calls.entries().is_empty());
}

#[tokio::test]
async fn the_token_form_reports_only_the_missing_client_id() {
    let app = fixture(vec![], no_signer());
    let reply = call(
        &app.router,
        form_post(TOKEN_PATH, "grant_type=authorization_code"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(reply.body, MISSING_CLIENT_ID);
}

#[tokio::test]
async fn a_gateway_client_on_the_root_token_route_reaches_the_aggregate_grant() {
    let app = fixture(vec![], no_signer());
    let reply = call(
        &app.router,
        form_post(
            TOKEN_PATH,
            "grant_type=authorization_code&client_id=llm_dcrc_abc",
        ),
    )
    .await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(reply.body, NO_MASTER_KEY);
    assert_eq!(reply.header("cache-control"), Some("no-store"));
    assert_eq!(reply.header("pragma"), Some("no-cache"));
    assert!(app.calls.entries().is_empty());
}

#[tokio::test]
async fn a_named_token_route_never_takes_the_gateway_branch() {
    let app = fixture(vec![oauth_server("")], no_signer());
    let reply = call(
        &app.router,
        form_post(
            &named_token_uri(),
            "grant_type=authorization_code&client_id=llm_dcrc_abc",
        ),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.body, "\"exchange\"");
    assert_eq!(
        app.calls.entries(),
        vec![GATEWAY_CLIENT_EXCHANGE.to_owned()]
    );
}

#[tokio::test]
async fn a_named_token_route_does_not_fall_back_to_the_root_server() {
    let app = fixture(vec![oauth_server("")], no_signer());
    let reply = call(
        &app.router,
        form_post(
            "/missing/token",
            "grant_type=authorization_code&client_id=client-1",
        ),
    )
    .await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert_eq!(reply.body, SERVER_NOT_FOUND);
    assert!(app.calls.entries().is_empty());
}

#[tokio::test]
async fn the_named_token_route_forwards_every_form_field() {
    let app = fixture(vec![oauth_server("")], no_signer());
    let reply = call(&app.router, form_post(&named_token_uri(), FULL_FORM)).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.header("content-type"), Some("application/json"));
    assert_eq!(reply.header("cache-control"), Some("no-store"));
    assert_eq!(reply.header("pragma"), Some("no-cache"));
    assert_eq!(reply.body, "\"exchange\"");
    assert_eq!(app.calls.entries(), vec![FULL_EXCHANGE.to_owned()]);
}

#[tokio::test]
async fn a_client_id_that_names_no_server_falls_back_to_the_single_oauth_server() {
    let app = fixture(vec![oauth_server("")], no_signer());
    let reply = call(
        &app.router,
        form_post(
            TOKEN_PATH,
            "grant_type=refresh_token&client_id=client-1&refresh_token=r1",
        ),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(app.calls.entries(), vec![REFRESH_EXCHANGE.to_owned()]);
}

#[tokio::test]
async fn a_client_id_that_matches_a_server_id_reaches_that_server() {
    let app = fixture(
        vec![
            server_named("server-id-1", "named-1", r#","auth_type":"oauth2""#),
            server_named("server-id-2", "named-2", r#","auth_type":"oauth2""#),
        ],
        no_signer(),
    );
    let reply = call(
        &app.router,
        form_post(
            TOKEN_PATH,
            "grant_type=authorization_code&client_id=server-id-2",
        ),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(app.calls.entries(), vec![ID_EXCHANGE.to_owned()]);
}

#[tokio::test]
async fn an_unknown_client_with_no_oauth_fallback_is_a_404() {
    let app = fixture(vec![], no_signer());
    let reply = call(
        &app.router,
        form_post(
            TOKEN_PATH,
            "grant_type=authorization_code&client_id=client-1",
        ),
    )
    .await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert_eq!(reply.body, SERVER_NOT_FOUND);
}

#[tokio::test]
async fn a_flow_error_keeps_its_status_and_detail() {
    let flows = FakeFlows::new().replying(Err(FlowError {
        status: StatusCode::BAD_REQUEST,
        detail: Json::Text("upstream said no".to_owned()),
    }));
    let app = with_flows(vec![oauth_server("")], no_signer(), flows);
    let reply = call(
        &app.router,
        form_post(
            &named_token_uri(),
            "grant_type=authorization_code&client_id=client-1",
        ),
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(reply.body, r#"{"detail":"upstream said no"}"#);
}

#[tokio::test]
async fn the_revoke_form_requires_token_and_client_id() {
    let app = fixture(vec![], no_signer());
    let reply = call(&app.router, empty_post(REVOKE_PATH)).await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(reply.body, MISSING_BOTH_REVOKE);
}

#[tokio::test]
async fn revoke_refuses_a_client_the_gateway_never_issued() {
    let app = fixture(vec![], no_signer());
    let reply = call(
        &app.router,
        form_post(REVOKE_PATH, "token=abc&client_id=not-a-gateway-client"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        reply.body,
        r#"{"error":"invalid_client","error_description":"unknown or malformed client_id"}"#
    );
    assert_eq!(reply.header("cache-control"), Some("no-store"));
    assert_eq!(reply.header("pragma"), Some("no-cache"));
}

#[tokio::test]
async fn introspect_authenticates_before_it_reads_the_form() {
    let app = denying(vec![], no_signer());
    let reply = call(&app.router, empty_post(INTROSPECT_PATH)).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        reply.body,
        r#"{"error":{"message":"invalid key","type":"auth_error","param":"None","code":"401"}}"#
    );
}

#[tokio::test]
async fn introspect_requires_a_token_after_authentication() {
    let app = fixture(vec![], no_signer());
    let reply = call(&app.router, form_post(INTROSPECT_PATH, "client_id=x")).await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(reply.body, MISSING_TOKEN);
}

#[tokio::test]
async fn introspect_reports_the_missing_master_key() {
    let app = fixture(vec![], no_signer());
    let reply = call(&app.router, form_post(INTROSPECT_PATH, "token=abc")).await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(reply.body, NO_MASTER_KEY);
    assert_eq!(reply.header("cache-control"), Some("no-store"));
    assert_eq!(reply.header("pragma"), Some("no-cache"));
}

#[tokio::test]
async fn introspect_answers_an_inactive_body_for_a_token_it_cannot_vouch_for() {
    let app = signed(vec![], no_signer(), "sk-test-master");
    let reply = call(&app.router, form_post(INTROSPECT_PATH, "token=abc")).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.header("content-type"), Some("application/json"));
    assert_eq!(reply.header("cache-control"), Some("no-store"));
    assert_eq!(reply.header("pragma"), Some("no-cache"));
    assert_eq!(reply.body, r#"{"active":false}"#);
}

#[tokio::test]
async fn a_token_form_over_the_body_cap_is_refused() {
    let app = fixture(vec![], no_signer());
    let body = format!(
        "grant_type=authorization_code&client_id={}",
        "a".repeat(0x0010_0000)
    );
    let reply = call(&app.router, form_post(TOKEN_PATH, &body)).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        reply.body,
        r#"{"detail":"There was an error parsing the body"}"#
    );
}

#[tokio::test]
async fn a_multipart_body_is_not_read_as_the_token_form() {
    let app = fixture(vec![], no_signer());
    let request = Request::builder()
        .method("POST")
        .uri(TOKEN_PATH)
        .header("content-type", "multipart/form-data; boundary=b")
        .body(Body::from(
            "--b\r\nContent-Disposition: form-data; name=\"grant_type\"\r\n\r\nauthorization_code\r\n--b--\r\n",
        ))
        .expect("the multipart request builds");
    let reply = call(&app.router, request).await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(reply.body, MISSING_BOTH_TOKEN);
}

#[tokio::test]
async fn the_root_token_route_reads_mcp_server_name_from_the_query() {
    let app = fixture(two_oauth_servers(), no_signer());
    let reply = call(
        &app.router,
        form_post(
            "/token?mcp_server_name=named-1",
            "grant_type=authorization_code&client_id=client-1",
        ),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(
        app.calls.entries(),
        vec![QUERY_SELECTED_EXCHANGE.to_owned()]
    );
}

#[tokio::test]
async fn a_query_server_name_keeps_the_root_token_route_out_of_the_gateway_branch() {
    let app = fixture(two_oauth_servers(), no_signer());
    let reply = call(
        &app.router,
        form_post(
            "/token?mcp_server_name=named-1",
            "grant_type=authorization_code&client_id=llm_dcrc_abc",
        ),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(app.calls.entries(), vec![QUERY_GATEWAY_EXCHANGE.to_owned()]);
}

#[tokio::test]
async fn the_path_server_name_wins_over_the_query() {
    let app = fixture(two_oauth_servers(), no_signer());
    let reply = call(
        &app.router,
        form_post(
            "/named-2/token?mcp_server_name=named-1",
            "grant_type=authorization_code&client_id=client-1",
        ),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(app.calls.entries(), vec![PATH_WINS_EXCHANGE.to_owned()]);
}

#[tokio::test]
async fn an_external_caller_behind_a_trusted_proxy_cannot_use_a_private_servers_token_route() {
    let servers = vec![server_named(
        SERVER,
        SERVER,
        r#","auth_type":"oauth2","available_on_public_internet":false"#,
    )];
    let mut oauth_root = root(FakeFlows::new(), no_signer(), FakeAuth::allowing(), servers);
    oauth_root.trusted_network = Arc::new(trusted_proxy_settings());
    let app = oauth_root.router();
    let body = "grant_type=authorization_code&client_id=test-oauth-1";
    let outside = call(&app, proxied(form_post(TOKEN_PATH, body), "203.0.113.9")).await;
    assert_eq!(outside.status, StatusCode::NOT_FOUND);
    assert_eq!(outside.body, SERVER_NOT_FOUND);
    let inside = call(&app, proxied(form_post(TOKEN_PATH, body), "10.9.8.7")).await;
    assert_eq!(inside.status, StatusCode::OK);
}

#[tokio::test]
async fn introspect_passes_the_raw_bearer_header_to_route_auth() {
    let seen = Calls::default();
    let app = root(
        FakeFlows::new(),
        no_signer(),
        FakeAuth::recording(seen.clone()),
        vec![],
    )
    .router();
    let mut request = form_post(INTROSPECT_PATH, "token=abc");
    request.headers_mut().insert(
        header::AUTHORIZATION,
        HeaderValue::from_static("Bearer sk-valid"),
    );
    let reply = call(&app, request).await;
    assert_eq!(seen.entries(), vec!["Bearer sk-valid".to_owned()]);
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
}

#[tokio::test]
async fn introspect_keeps_a_basic_authorization_header_raw() {
    let seen = Calls::default();
    let app = root(
        FakeFlows::new(),
        no_signer(),
        FakeAuth::recording(seen.clone()),
        vec![],
    )
    .router();
    let mut request = form_post(INTROSPECT_PATH, "token=abc");
    request.headers_mut().insert(
        header::AUTHORIZATION,
        HeaderValue::from_static("Basic sk-valid"),
    );
    let reply = call(&app, request).await;
    assert_eq!(seen.entries(), vec!["Basic sk-valid".to_owned()]);
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
}

#[tokio::test]
async fn introspect_accepts_an_api_key_header() {
    let seen = Calls::default();
    let app = root(
        FakeFlows::new(),
        no_signer(),
        FakeAuth::parsing(seen.clone()),
        vec![],
    )
    .router();
    let mut request = form_post(INTROSPECT_PATH, "token=abc");
    request
        .headers_mut()
        .insert("api-key", HeaderValue::from_static("sk-valid"));
    let reply = call(&app, request).await;
    assert_eq!(seen.entries(), vec!["sk-valid".to_owned()]);
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
}

#[tokio::test]
async fn x_litellm_api_key_wins_over_authorization_on_introspect() {
    let seen = Calls::default();
    let app = root(
        FakeFlows::new(),
        no_signer(),
        FakeAuth::parsing(seen.clone()),
        vec![],
    )
    .router();
    let mut request = form_post(INTROSPECT_PATH, "token=abc");
    request
        .headers_mut()
        .insert("x-litellm-api-key", HeaderValue::from_static("sk-litellm"));
    request.headers_mut().insert(
        header::AUTHORIZATION,
        HeaderValue::from_static("Bearer sk-auth"),
    );
    let reply = call(&app, request).await;
    assert_eq!(seen.entries(), vec!["sk-litellm".to_owned()]);
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
}
