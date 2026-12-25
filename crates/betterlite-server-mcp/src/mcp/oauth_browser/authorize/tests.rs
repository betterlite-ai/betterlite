#![cfg(test)]

use axum::http::header::{self, HeaderValue};
use axum::http::{HeaderMap, StatusCode};
use betterlite_models::decisions::Json;
use serde::Deserialize;

use super::CLIENT_ID_REQUIRED;
use crate::mcp::oauth_browser::tests::support::{
    FakeFlows, FakeSessions, TestBrowser, get_request, header_text, json, oauth_server, post_json,
    response_as, response_json, response_text, send, server, server_named,
};
use crate::mcp::oauth_routes::ports::{FlowBody, FlowError, FlowReply};

const REDIRECT: &str = "redirect_uri=https%3A%2F%2Fclient.example.test%2Fcallback";

fn entry(calls: &FakeFlows) -> String {
    calls
        .calls
        .entries()
        .into_iter()
        .next()
        .expect("the flow was called once")
}

#[tokio::test]
async fn no_server_answers_404_with_the_litellm_detail() {
    let response = send(
        TestBrowser::default().router(),
        get_request(&format!("/authorize?{REDIRECT}")),
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        response_json(response).await,
        json(r#"{"detail":"MCP server not found"}"#)
    );
}

#[tokio::test]
async fn a_path_name_is_looked_up_before_the_id() {
    let flows = FakeFlows::default();
    let by_name = server_named(
        "a-id",
        "a-name",
        r#","server_name":"dup","auth_type":"oauth2","client_id":"client-a""#,
    );
    let by_id = server("dup", r#","auth_type":"oauth2","client_id":"client-b""#);
    let app = TestBrowser::default()
        .with_servers(vec![by_name, by_id])
        .with_flows(flows.clone())
        .router();
    let response = send(app, get_request(&format!("/dup/authorize?{REDIRECT}"))).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(entry(&flows).contains("server=a-id"));
}

#[tokio::test]
async fn a_single_oauth2_server_is_the_fallback_under_the_root() {
    let servers = vec![
        oauth_server("only-oauth"),
        server("plain", r#","auth_type":"api_key""#),
    ];
    let response = send(
        TestBrowser::default().with_servers(servers).router(),
        get_request(&format!("/authorize?{REDIRECT}")),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        response_json(response).await,
        json(&format!(
            r#"{{"detail":{{"error":"{CLIENT_ID_REQUIRED}"}}}}"#
        ))
    );
}

#[tokio::test]
async fn two_oauth2_servers_leave_the_root_with_no_fallback() {
    let servers = vec![oauth_server("one"), oauth_server("two")];
    let response = send(
        TestBrowser::default().with_servers(servers).router(),
        get_request(&format!("/authorize?{REDIRECT}")),
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_client_id_stored_on_the_record_wins_over_the_query() {
    let flows = FakeFlows::default();
    let configured = server(
        "svc",
        r#","auth_type":"oauth2","client_id":"client-stored""#,
    );
    let app = TestBrowser::default()
        .with_servers(vec![configured])
        .with_flows(flows.clone())
        .router();
    let response = send(
        app,
        get_request(&format!("/authorize?{REDIRECT}&client_id=client-query")),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(entry(&flows).contains("client=client-stored"));
}

#[tokio::test]
async fn the_query_client_id_is_used_when_the_record_has_none() {
    let flows = FakeFlows::default();
    let configured = server("svc", r#","auth_type":"oauth2""#);
    let app = TestBrowser::default()
        .with_servers(vec![configured])
        .with_flows(flows.clone())
        .router();
    let response = send(
        app,
        get_request(&format!("/svc/authorize?{REDIRECT}&client_id=client-query")),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(entry(&flows).contains("client=client-query"));
}

#[tokio::test]
async fn a_server_without_a_stored_or_queried_client_id_requires_one() {
    let configured = server("svc", r#","auth_type":"oauth2""#);
    let response = send(
        TestBrowser::default()
            .with_servers(vec![configured])
            .router(),
        get_request(&format!("/svc/authorize?{REDIRECT}")),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        response_json(response).await,
        json(&format!(
            r#"{{"detail":{{"error":"{CLIENT_ID_REQUIRED}"}}}}"#
        ))
    );
}

#[tokio::test]
async fn a_server_that_is_not_oauth_answers_400_server_not_oauth2() {
    let configured = server("plain", r#","auth_type":"api_key""#);
    let response = send(
        TestBrowser::default()
            .with_servers(vec![configured])
            .router(),
        get_request(&format!("/plain/authorize?{REDIRECT}&client_id=c")),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let expected = r#"{"detail":{"error":"server_not_oauth2","message":"MCP server 'plain' does not use OAuth (auth_type=MCPAuth.api_key). This server does not support the authorization-code flow; it has no client_id, authorize, token, or registration endpoint. Access is controlled by the server's configured auth_type and access groups"}}"#;
    assert_eq!(response_json(response).await, json(expected));
}

#[tokio::test]
async fn a_flow_failure_keeps_its_status_and_detail() {
    let flows = FakeFlows::default().with_failure(FlowError {
        status: StatusCode::BAD_GATEWAY,
        detail: Json::Text("upstream said no".to_owned()),
    });
    let configured = server("svc", r#","auth_type":"oauth2","client_id":"client-1""#);
    let app = TestBrowser::default()
        .with_servers(vec![configured])
        .with_flows(flows)
        .router();
    let response = send(app, get_request(&format!("/authorize?{REDIRECT}"))).await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(
        response_json(response).await,
        json(r#"{"detail":"upstream said no"}"#)
    );
}

#[tokio::test]
async fn a_flow_redirect_reply_reaches_the_browser() {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::LOCATION,
        HeaderValue::from_static("https://idp.example.test/authorize?client_id=c"),
    );
    let reply = FlowReply {
        status: StatusCode::FOUND,
        headers,
        body: FlowBody::Redirect,
    };
    let flows = FakeFlows::default().with_reply(reply);
    let configured = server("svc", r#","auth_type":"oauth2","client_id":"client-1""#);
    let app = TestBrowser::default()
        .with_servers(vec![configured])
        .with_flows(flows)
        .router();
    let response = send(app, get_request(&format!("/authorize?{REDIRECT}"))).await;
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(
        header_text(&response, "location"),
        "https://idp.example.test/authorize?client_id=c"
    );
}

#[tokio::test]
async fn a_gateway_dcr_client_id_takes_the_aggregate_authorize() {
    let response = send(
        TestBrowser::default().router(),
        get_request(&format!("/authorize?{REDIRECT}&client_id=llm_dcrc_bogus")),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(header_text(&response, "cache-control"), "no-store");
    assert_eq!(
        response_json(response).await,
        json(r#"{"error":"invalid_client","error_description":"unknown or malformed client_id"}"#)
    );
}

#[tokio::test]
async fn an_authorize_without_redirect_uri_is_422() {
    let response = send(TestBrowser::default().router(), get_request("/authorize")).await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        response_json(response).await,
        json(
            r#"{"detail":[{"type":"missing","loc":["query","redirect_uri"],"msg":"Field required","input":null}]}"#
        )
    );
}

#[tokio::test]
async fn the_mcp_session_route_requires_redirect_uri_and_client_id() {
    let response = send(
        TestBrowser::default().router(),
        get_request("/authorize/mcp-session"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        response_json(response).await,
        json(
            r#"{"detail":[{"type":"missing","loc":["query","redirect_uri"],"msg":"Field required","input":null},{"type":"missing","loc":["query","client_id"],"msg":"Field required","input":null}]}"#
        )
    );
}

#[tokio::test]
async fn the_mcp_session_route_validates_the_gateway_client() {
    let response = send(
        TestBrowser::default().router(),
        get_request(&format!(
            "/authorize/mcp-session?{REDIRECT}&client_id=plain"
        )),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        response_json(response).await,
        json(r#"{"error":"invalid_client","error_description":"unknown or malformed client_id"}"#)
    );
}

#[tokio::test]
async fn a_root_client_id_that_names_a_server_skips_the_single_server_fallback() {
    let flows = FakeFlows::default();
    let app = TestBrowser::default()
        .with_servers(vec![oauth_server("one"), oauth_server("two")])
        .with_flows(flows.clone())
        .router();
    let response = send(
        app,
        get_request(&format!("/authorize?{REDIRECT}&client_id=one")),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(entry(&flows).contains("server=one"));
}

#[tokio::test]
async fn a_named_route_with_an_unknown_name_does_not_fall_back_to_a_single_server() {
    let response = send(
        TestBrowser::default()
            .with_servers(vec![oauth_server("only")])
            .router(),
        get_request(&format!("/nope/authorize?{REDIRECT}&client_id=c")),
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        response_json(response).await,
        json(r#"{"detail":"MCP server not found"}"#)
    );
}

#[tokio::test]
async fn a_named_route_with_a_gateway_client_id_still_runs_the_server_flow() {
    let flows = FakeFlows::default();
    let configured = server(
        "svc",
        r#","auth_type":"oauth2","client_id":"client-stored""#,
    );
    let app = TestBrowser::default()
        .with_servers(vec![configured])
        .with_flows(flows.clone())
        .router();
    let response = send(
        app,
        get_request(&format!(
            "/svc/authorize?{REDIRECT}&client_id=llm_dcrc_bogus"
        )),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(entry(&flows).contains("server=svc"));
}

#[tokio::test]
async fn a_query_server_name_runs_the_server_flow_instead_of_the_gateway_branch() {
    let flows = FakeFlows::default();
    let configured = server(
        "svc",
        r#","auth_type":"oauth2","client_id":"client-stored""#,
    );
    let app = TestBrowser::default()
        .with_servers(vec![configured])
        .with_flows(flows.clone())
        .router();
    let response = send(
        app,
        get_request(&format!(
            "/authorize?{REDIRECT}&client_id=llm_dcrc_bogus&mcp_server_name=svc"
        )),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let call = entry(&flows);
    assert!(call.contains("server=svc"));
    assert!(call.contains("client=client-stored"));
}

#[tokio::test]
async fn a_query_server_name_disables_the_single_server_fallback() {
    let response = send(
        TestBrowser::default()
            .with_servers(vec![oauth_server("only")])
            .router(),
        get_request(&format!("/authorize?{REDIRECT}&mcp_server_name=missing")),
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        response_json(response).await,
        json(r#"{"detail":"MCP server not found"}"#)
    );
}

#[tokio::test]
async fn an_empty_query_server_name_keeps_the_gateway_branch_off() {
    let response = send(
        TestBrowser::default()
            .with_servers(vec![oauth_server("only")])
            .router(),
        get_request(&format!(
            "/authorize?{REDIRECT}&client_id=llm_dcrc_bogus&mcp_server_name="
        )),
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        response_json(response).await,
        json(r#"{"detail":"MCP server not found"}"#)
    );
}

#[derive(Deserialize)]
struct RegisteredClient {
    client_id: String,
}

#[tokio::test]
async fn a_session_route_takes_the_aggregate_branch_without_a_resource() {
    let app = TestBrowser::default()
        .with_sessions(FakeSessions {
            user_id: Some("user-1".to_owned()),
        })
        .router();
    let registered = send(
        app.clone(),
        post_json(
            "/register",
            r#"{"redirect_uris":["https://client.example.test/callback"]}"#,
        ),
    )
    .await;
    assert_eq!(registered.status(), StatusCode::CREATED);
    let client: RegisteredClient = response_as(registered).await;
    let response = send(
        app,
        get_request(&format!(
            "/authorize/mcp-session?{REDIRECT}&client_id={}&response_type=code&code_challenge=abc&code_challenge_method=S256",
            client.client_id
        )),
    )
    .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        header_text(&response, "location"),
        "http://proxy.example.test/ui/connect?connect_flow=fresh-token"
    );
}

#[tokio::test]
async fn a_gateway_dcr_client_without_a_proxy_api_resource_takes_the_connect_page() {
    let app = TestBrowser::default()
        .with_sessions(FakeSessions {
            user_id: Some("user-1".to_owned()),
        })
        .router();
    let registered = send(
        app.clone(),
        post_json(
            "/register",
            r#"{"redirect_uris":["https://client.example.test/callback"]}"#,
        ),
    )
    .await;
    assert_eq!(registered.status(), StatusCode::CREATED);
    let client: RegisteredClient = response_as(registered).await;
    let response = send(
        app,
        get_request(&format!(
            "/authorize?{REDIRECT}&client_id={}&response_type=code&code_challenge=abc&code_challenge_method=S256",
            client.client_id
        )),
    )
    .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        header_text(&response, "location"),
        "http://proxy.example.test/ui/connect?connect_flow=fresh-token"
    );
}

#[tokio::test]
async fn a_gateway_dcr_client_with_the_proxy_api_resource_takes_the_consent_page() {
    let app = TestBrowser::default()
        .with_sessions(FakeSessions {
            user_id: Some("user-1".to_owned()),
        })
        .router();
    let registered = send(
        app.clone(),
        post_json(
            "/register",
            r#"{"redirect_uris":["http://127.0.0.1:51234/callback"]}"#,
        ),
    )
    .await;
    assert_eq!(registered.status(), StatusCode::CREATED);
    let client: RegisteredClient = response_as(registered).await;
    let response = send(
        app,
        get_request(&format!(
            "/authorize?redirect_uri=http%3A%2F%2F127.0.0.1%3A51234%2Fcallback&client_id={}&response_type=code&code_challenge=abc&code_challenge_method=S256&resource=http%3A%2F%2Fproxy.example.test",
            client.client_id
        )),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header_text(&response, "x-frame-options"), "DENY");
    assert_eq!(
        header_text(&response, "content-security-policy"),
        "frame-ancestors 'none'"
    );
    assert_eq!(
        response_text(response).await,
        "consent http://127.0.0.1:51234 user-1 fresh-token http://proxy.example.test/authorize/complete"
    );
}

#[tokio::test]
async fn a_session_route_with_the_proxy_api_resource_still_takes_the_connect_page() {
    let app = TestBrowser::default()
        .with_sessions(FakeSessions {
            user_id: Some("user-1".to_owned()),
        })
        .router();
    let registered = send(
        app.clone(),
        post_json(
            "/register",
            r#"{"redirect_uris":["https://client.example.test/callback"]}"#,
        ),
    )
    .await;
    assert_eq!(registered.status(), StatusCode::CREATED);
    let client: RegisteredClient = response_as(registered).await;
    let response = send(
        app,
        get_request(&format!(
            "/authorize/mcp-session?{REDIRECT}&client_id={}&response_type=code&code_challenge=abc&code_challenge_method=S256&resource=http%3A%2F%2Fproxy.example.test",
            client.client_id
        )),
    )
    .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        header_text(&response, "location"),
        "http://proxy.example.test/ui/connect?connect_flow=fresh-token"
    );
}
