#![cfg(test)]

use axum::http::StatusCode;
use betterlite_mcp::redirect_trust::shape::RedirectUriRejected;
use betterlite_mcp::server_record::MCPServer;
use betterlite_models::decisions::Json;

use super::params::{base_url_without_query, merged_url};
use crate::mcp::auth_flows::tests::testing::{
    AUTHORIZATION_URL, CLIENT_REDIRECT, TOKEN_URL, World, bridge_callback_server, enforced,
    ephemeral, field, flow_server, header_value, location, relay_server, sealed_state_json,
    stored_client_server,
};
use crate::mcp::dcr_flows::shared::endpoint_not_configured_detail;
use crate::mcp::dcr_flows::tests::testing::{PROXY_BASE, SERVER, request, server as dcr_server};
use crate::mcp::oauth_routes::ports::{AuthorizeArgs, FlowError, FlowReply, RequestParts};

const PKCE_REQUIRED: &str = "This server requires PKCE: send code_challenge with code_challenge_method=S256 on the authorization request";

fn authorize_args<'flow>(
    request: &'flow RequestParts,
    server: &'flow MCPServer,
) -> AuthorizeArgs<'flow> {
    AuthorizeArgs {
        request,
        server,
        client_id: "client-1",
        redirect_uri: CLIENT_REDIRECT,
        state: "client-state",
        code_challenge: Some("challenge"),
        code_challenge_method: Some("S256"),
        response_type: None,
        scope: None,
        ephemeral_dcr_client: None,
    }
}

async fn callback_reply(world: &World, server: &MCPServer, request: &RequestParts) -> FlowReply {
    let flows = world.flows();
    let args = authorize_args(request, server);
    flows
        .authorize_with_server(args)
        .await
        .expect("the callback arm answers")
}

#[tokio::test]
async fn missing_authorization_url_answers_the_endpoint_detail() {
    let mut server = flow_server("");
    server.fields.authorization_url = None;
    server.fields.configured_authorization_url = None;
    let expected = endpoint_not_configured_detail(
        &server,
        "authorization url",
        "set Authorization URL and Token URL manually",
        "set Issuer to discover them from the identity provider (RFC 8414)",
    );
    let world = World::default();
    let flows = world.flows();
    let request = request();
    let args = authorize_args(&request, &server);
    let error = flows
        .authorize_with_server(args)
        .await
        .expect_err("a server without an authorization url is refused");
    assert_eq!(error.status, StatusCode::BAD_REQUEST);
    assert_eq!(error.detail, Json::Text(expected));
}

#[tokio::test]
async fn bridge_relay_redirect_keeps_the_client_registration() {
    let mut server = relay_server();
    server.fields.authorization_url =
        Some(format!("{AUTHORIZATION_URL}?prompt=login&client_id=stale"));
    let world = World::default();
    let flows = world.flows();
    let request = request();
    let args = authorize_args(&request, &server);
    let reply = flows
        .authorize_with_server(args)
        .await
        .expect("the relay arm answers without a login");
    assert_eq!(reply.status, StatusCode::TEMPORARY_REDIRECT);
    assert!(reply.headers.get("set-cookie").is_none());
    assert_eq!(
        location(&reply),
        format!(
            "{AUTHORIZATION_URL}?prompt=login&client_id=client-1&redirect_uri=https%3A%2F%2Fproxy.example.test%2Fclient%2Fcb&state=client-state&response_type=code&code_challenge=challenge&code_challenge_method=S256"
        )
    );
    assert!(world.users.calls.entries().is_empty());
}

#[tokio::test]
async fn relay_arm_requires_s256() {
    let server = relay_server();
    let world = World::default();
    let flows = world.flows();
    let request = request();
    let mut args = authorize_args(&request, &server);
    args.code_challenge_method = None;
    let error = flows
        .authorize_with_server(args)
        .await
        .expect_err("a relay without PKCE is refused");
    assert_eq!(error.status, StatusCode::BAD_REQUEST);
    assert_eq!(error.detail, Json::Text(PKCE_REQUIRED.to_owned()));
}

#[tokio::test]
async fn bridge_callback_arm_requires_s256() {
    let server = bridge_callback_server();
    let world = World::default();
    let flows = world.flows();
    let request = request();
    let mut args = authorize_args(&request, &server);
    args.code_challenge = None;
    let error = flows
        .authorize_with_server(args)
        .await
        .expect_err("a bridge without PKCE is refused");
    assert_eq!(error.status, StatusCode::BAD_REQUEST);
    assert_eq!(error.detail, Json::Text(PKCE_REQUIRED.to_owned()));
}

#[tokio::test]
async fn callback_arm_merges_params_and_sets_the_state_cookie() {
    let mut server = stored_client_server("");
    server.fields.authorization_url = Some(format!("{AUTHORIZATION_URL}?prompt=login"));
    server.fields.scopes = Some(vec!["read".to_owned(), "write".to_owned()]);
    let world = World::default();
    let request = request();
    let reply = callback_reply(&world, &server, &request).await;
    assert_eq!(reply.status, StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(
        location(&reply),
        format!(
            "{AUTHORIZATION_URL}?prompt=login&client_id=server-client&redirect_uri=https%3A%2F%2Fproxy.example.test%2Fcallback&state=entropy-1-32&response_type=code&scope=read+write&code_challenge=challenge&code_challenge_method=S256"
        )
    );
    let cookie =
        header_value(&reply, "set-cookie").expect("the callback arm sets the state cookie");
    assert!(cookie.starts_with("mcp_oauth_state_entropy-1-32="));
    assert!(cookie.contains("HttpOnly"));
    assert!(cookie.contains("Max-Age=600"));
    assert!(cookie.contains("Path=/"));
    assert!(cookie.contains("SameSite=lax"));
    assert!(cookie.contains("Secure"));
    assert!(world.users.calls.entries().is_empty());
}

#[tokio::test]
async fn the_callback_location_is_percent_encoded() {
    let mut server = stored_client_server("");
    server.fields.authorization_url = Some("https://idp.example.test/sign in".to_owned());
    let world = World::default();
    let request = request();
    let reply = callback_reply(&world, &server, &request).await;
    assert_eq!(reply.status, StatusCode::TEMPORARY_REDIRECT);
    assert!(
        location(&reply).starts_with(
            "https://idp.example.test/sign%20in?client_id=server-client&redirect_uri="
        )
    );
}

#[tokio::test]
async fn callback_arm_seals_the_client_callback_and_original_state() {
    let mut server = stored_client_server("");
    server.fields.authorization_url = Some(format!("{AUTHORIZATION_URL}?prompt=login"));
    let world = World::default();
    let request = request();
    callback_reply(&world, &server, &request).await;
    let sealed = sealed_state_json(&world.cipher);
    assert_eq!(
        field(&sealed, "base_url"),
        Json::Text(CLIENT_REDIRECT.to_owned())
    );
    assert_eq!(
        field(&sealed, "client_redirect_uri"),
        Json::Text(CLIENT_REDIRECT.to_owned())
    );
    assert_eq!(
        field(&sealed, "original_state"),
        Json::Text("client-state".to_owned())
    );
    assert_eq!(field(&sealed, "mcp_server_id"), Json::Null);
    assert_eq!(field(&sealed, "litellm_user_id"), Json::Null);
    assert_eq!(field(&sealed, "oauth_nonce"), Json::Null);
    assert_eq!(field(&sealed, "dcr_client_id"), Json::Null);
}

#[tokio::test]
async fn enforce_binding_adds_openid_and_requests_a_nonce() {
    let server = enforced(flow_server(""));
    let mut world = World::default();
    world.users.session = Some("user-1".to_owned());
    world.users.reachable = true;
    let flows = world.flows();
    let request = request();
    let mut args = authorize_args(&request, &server);
    args.scope = Some("read");
    let reply = flows
        .authorize_with_server(args)
        .await
        .expect("the signed-in user reaches the upstream");
    assert_eq!(reply.status, StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(
        location(&reply),
        format!(
            "{AUTHORIZATION_URL}?client_id=client-1&redirect_uri=https%3A%2F%2Fproxy.example.test%2Fcallback&state=entropy-2-32&response_type=code&nonce=entropy-1-32&scope=openid+read&code_challenge=challenge&code_challenge_method=S256"
        )
    );
    assert_eq!(
        world.entropy.issued(),
        vec!["entropy-1-32".to_owned(), "entropy-2-32".to_owned()]
    );
    let cookie = header_value(&reply, "set-cookie").expect("the state cookie is set");
    assert!(cookie.starts_with("mcp_oauth_state_entropy-2-32="));
}

#[tokio::test]
async fn enforce_binding_seals_the_user_server_and_nonce() {
    let server = enforced(flow_server(""));
    let mut world = World::default();
    world.users.session = Some("user-1".to_owned());
    world.users.reachable = true;
    let flows = world.flows();
    let request = request();
    let args = authorize_args(&request, &server);
    flows
        .authorize_with_server(args)
        .await
        .expect("the signed-in user reaches the upstream");
    let sealed = sealed_state_json(&world.cipher);
    assert_eq!(
        field(&sealed, "litellm_user_id"),
        Json::Text("user-1".to_owned())
    );
    assert_eq!(
        field(&sealed, "mcp_server_id"),
        Json::Text(SERVER.to_owned())
    );
    assert_eq!(
        field(&sealed, "oauth_nonce"),
        Json::Text("entropy-1-32".to_owned())
    );
    assert_eq!(
        world.users.calls.entries(),
        vec![
            "uses_gateway".to_owned(),
            "session".to_owned(),
            format!("reach user-1 {SERVER}"),
        ]
    );
}

#[tokio::test]
async fn enforce_binding_without_a_user_redirects_to_login() {
    let server = enforced(flow_server(""));
    let world = World::default();
    let flows = world.flows();
    let request = request();
    let args = authorize_args(&request, &server);
    let reply = flows
        .authorize_with_server(args)
        .await
        .expect("an unknown user is sent to the login");
    assert_eq!(reply.status, StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(
        location(&reply),
        format!("{PROXY_BASE}/sso/key/generate?return_to=%2Fmcp%2Fauthorize")
    );
    assert!(reply.headers.get("set-cookie").is_none());
}

#[tokio::test]
async fn enforce_binding_without_a_credential_grant_is_access_denied() {
    let server = enforced(flow_server(""));
    let mut world = World::default();
    world.users.gateway_credential = Some(());
    let flows = world.flows();
    let request = request();
    let args = authorize_args(&request, &server);
    let reply = flows
        .authorize_with_server(args)
        .await
        .expect("the denial reaches the client redirect");
    assert_eq!(reply.status, StatusCode::FOUND);
    let denied_location = location(&reply);
    assert!(denied_location.starts_with(&format!(
        "{CLIENT_REDIRECT}?error=access_denied&error_description=the+signed-in+user+has+no+access+to+MCP+server+%27{SERVER}%27"
    )));
    assert!(denied_location.contains("state=client-state"));
    assert_eq!(
        world.users.calls.entries(),
        vec![
            "uses_gateway".to_owned(),
            "credential_user test-oauth-1".to_owned()
        ]
    );
}

#[tokio::test]
async fn a_user_who_cannot_reach_the_server_is_access_denied() {
    let server = enforced(flow_server(""));
    let mut world = World::default();
    world.users.session = Some("user-1".to_owned());
    let flows = world.flows();
    let request = request();
    let args = authorize_args(&request, &server);
    let reply = flows
        .authorize_with_server(args)
        .await
        .expect("the denial reaches the client redirect");
    assert_eq!(reply.status, StatusCode::FOUND);
    assert!(location(&reply).contains("error=access_denied"));
}

#[tokio::test]
async fn a_reachability_error_is_passed_on() {
    let server = enforced(flow_server(""));
    let mut world = World::default();
    world.users.session = Some("user-1".to_owned());
    world.users.reach_error = Some(FlowError {
        status: StatusCode::SERVICE_UNAVAILABLE,
        detail: Json::Text("the user store is down".to_owned()),
    });
    let flows = world.flows();
    let request = request();
    let args = authorize_args(&request, &server);
    let error = flows
        .authorize_with_server(args)
        .await
        .expect_err("a 5xx reachability failure is not hidden");
    assert_eq!(error.status, StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn a_gateway_credential_user_wins_over_the_session() {
    let server = enforced(flow_server(""));
    let mut world = World::default();
    world.users.gateway_credential = Some(());
    world.users.credential_user = Some("user-7".to_owned());
    world.users.session = Some("user-9".to_owned());
    world.users.reachable = true;
    let flows = world.flows();
    let request = request();
    let args = authorize_args(&request, &server);
    flows
        .authorize_with_server(args)
        .await
        .expect("the credential user reaches the upstream");
    assert_eq!(
        world.users.calls.entries(),
        vec![
            "uses_gateway".to_owned(),
            format!("credential_user {SERVER}"),
            format!("reach user-7 {SERVER}"),
        ]
    );
    assert_eq!(
        field(&sealed_state_json(&world.cipher), "litellm_user_id"),
        Json::Text("user-7".to_owned())
    );
}

#[tokio::test]
async fn bridge_callback_arm_seals_the_ephemeral_client() {
    let server = bridge_callback_server();
    let ephemeral_client = ephemeral();
    let mut world = World::default();
    world.users.session = Some("user-1".to_owned());
    world.users.reachable = true;
    let flows = world.flows();
    let request = request();
    let mut args = authorize_args(&request, &server);
    args.ephemeral_dcr_client = Some(&ephemeral_client);
    let reply = flows
        .authorize_with_server(args)
        .await
        .expect("the bridge callback arm answers");
    assert_eq!(reply.status, StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(
        location(&reply),
        format!(
            "{AUTHORIZATION_URL}?client_id=client-1&redirect_uri=https%3A%2F%2Fproxy.example.test%2Fcallback&state=entropy-1-32&response_type=code&code_challenge=challenge&code_challenge_method=S256"
        )
    );
    let sealed = sealed_state_json(&world.cipher);
    assert_eq!(
        field(&sealed, "dcr_client_id"),
        Json::Text("ephemeral-1".to_owned())
    );
    assert_eq!(
        field(&sealed, "dcr_client_secret"),
        Json::Text("ephemeral-secret".to_owned())
    );
    assert_eq!(
        field(&sealed, "dcr_token_endpoint_auth_method"),
        Json::Text("client_secret_basic".to_owned())
    );
    assert_eq!(
        field(&sealed, "mcp_server_id"),
        Json::Text(SERVER.to_owned())
    );
}

#[tokio::test]
async fn an_untrusted_redirect_uri_is_rejected() {
    let server = flow_server("");
    let world = World::default();
    let flows = world.flows();
    let request = request();
    let mut args = authorize_args(&request, &server);
    args.redirect_uri = "https://evil.example.test/cb";
    let error = flows
        .authorize_with_server(args)
        .await
        .expect_err("an unlisted origin is refused");
    assert_eq!(error.status, RedirectUriRejected::STATUS);
}

#[tokio::test]
async fn an_allowlisted_origin_is_accepted() {
    let server = flow_server("");
    let mut world = World::default();
    world.allowlists.origins = vec!["client.example.test".to_owned()];
    let flows = world.flows();
    let request = request();
    let mut args = authorize_args(&request, &server);
    args.redirect_uri = "https://client.example.test/cb";
    let reply = flows
        .authorize_with_server(args)
        .await
        .expect("the allowlisted origin is trusted");
    assert_eq!(reply.status, StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(
        field(&sealed_state_json(&world.cipher), "base_url"),
        Json::Text("https://client.example.test/cb".to_owned())
    );
}

#[test]
fn merged_url_lets_new_values_win_and_keeps_earlier_positions() {
    let merged = merged_url(
        "https://idp.example.test/authorize?prompt=login&client_id=stale&blank=&prompt=second",
        &[
            ("client_id".to_owned(), "client-1".to_owned()),
            ("state".to_owned(), "relay".to_owned()),
        ],
    )
    .expect("the url parses");
    assert_eq!(
        merged,
        "https://idp.example.test/authorize?prompt=second&client_id=client-1&state=relay"
    );
}

#[test]
fn base_url_without_query_keeps_the_fragment() {
    assert_eq!(
        base_url_without_query("https://client.example.test/cb?a=1#part"),
        "https://client.example.test/cb#part"
    );
    assert_eq!(
        base_url_without_query("https://client.example.test/cb"),
        "https://client.example.test/cb"
    );
}

#[tokio::test]
async fn enforce_binding_requires_s256() {
    let server = enforced(flow_server(""));
    let world = World::default();
    let flows = world.flows();
    let request = request();
    let mut args = authorize_args(&request, &server);
    args.code_challenge = None;
    let error = flows
        .authorize_with_server(args)
        .await
        .expect_err("identity binding needs PKCE");
    assert_eq!(error.status, StatusCode::BAD_REQUEST);
    assert_eq!(error.detail, Json::Text(PKCE_REQUIRED.to_owned()));
}

#[tokio::test]
async fn a_true_passthrough_bridge_resolves_no_subject() {
    let server = dcr_server(
        SERVER,
        &format!(
            r#","auth_type":"true_passthrough","dcr_bridge":true,"authorization_url":"{AUTHORIZATION_URL}","token_url":"{TOKEN_URL}""#
        ),
    );
    let world = World::default();
    let flows = world.flows();
    let request = request();
    let args = authorize_args(&request, &server);
    let reply = flows
        .authorize_with_server(args)
        .await
        .expect("a passthrough bridge answers without a login");
    assert_eq!(reply.status, StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(
        location(&reply),
        format!(
            "{AUTHORIZATION_URL}?client_id=client-1&redirect_uri=https%3A%2F%2Fproxy.example.test%2Fcallback&state=entropy-1-32&response_type=code&code_challenge=challenge&code_challenge_method=S256"
        )
    );
    assert!(world.users.calls.entries().is_empty());
}

#[tokio::test]
async fn a_bridge_callback_without_an_ephemeral_client_does_not_relay() {
    let server = bridge_callback_server();
    let mut world = World::default();
    world.users.session = Some("user-1".to_owned());
    world.users.reachable = true;
    let flows = world.flows();
    let request = request();
    let args = authorize_args(&request, &server);
    let reply = flows
        .authorize_with_server(args)
        .await
        .expect("a bridge without an upstream registration takes the callback arm");
    assert_eq!(reply.status, StatusCode::TEMPORARY_REDIRECT);
    assert!(header_value(&reply, "set-cookie").is_some());
    assert_eq!(
        location(&reply),
        format!(
            "{AUTHORIZATION_URL}?client_id=client-1&redirect_uri=https%3A%2F%2Fproxy.example.test%2Fcallback&state=entropy-1-32&response_type=code&code_challenge=challenge&code_challenge_method=S256"
        )
    );
    assert_eq!(
        field(&sealed_state_json(&world.cipher), "mcp_server_id"),
        Json::Text(SERVER.to_owned())
    );
}

#[tokio::test]
async fn a_given_relay_response_type_is_forwarded() {
    let mut server = relay_server();
    server.fields.authorization_url = Some(format!("{AUTHORIZATION_URL}?prompt=login"));
    let world = World::default();
    let flows = world.flows();
    let request = request();
    let mut args = authorize_args(&request, &server);
    args.response_type = Some("token");
    let reply = flows
        .authorize_with_server(args)
        .await
        .expect("the relay arm answers");
    assert_eq!(
        location(&reply),
        format!(
            "{AUTHORIZATION_URL}?prompt=login&client_id=client-1&redirect_uri=https%3A%2F%2Fproxy.example.test%2Fclient%2Fcb&state=client-state&response_type=token&code_challenge=challenge&code_challenge_method=S256"
        )
    );
}

#[tokio::test]
async fn a_given_callback_response_type_is_forwarded() {
    let server = flow_server("");
    let world = World::default();
    let flows = world.flows();
    let request = request();
    let mut args = authorize_args(&request, &server);
    args.response_type = Some("token");
    let reply = flows
        .authorize_with_server(args)
        .await
        .expect("the callback arm answers");
    assert_eq!(
        location(&reply),
        format!(
            "{AUTHORIZATION_URL}?client_id=client-1&redirect_uri=https%3A%2F%2Fproxy.example.test%2Fcallback&state=entropy-1-32&response_type=token&code_challenge=challenge&code_challenge_method=S256"
        )
    );
}

#[tokio::test]
async fn a_configured_upstream_resource_joins_the_query() {
    let server = flow_server(r#","upstream_resource":"https://mcp.example.test/sse""#);
    let world = World::default();
    let flows = world.flows();
    let request = request();
    let args = authorize_args(&request, &server);
    let reply = flows
        .authorize_with_server(args)
        .await
        .expect("the callback arm answers");
    assert_eq!(
        location(&reply),
        format!(
            "{AUTHORIZATION_URL}?client_id=client-1&redirect_uri=https%3A%2F%2Fproxy.example.test%2Fcallback&state=entropy-1-32&response_type=code&code_challenge=challenge&code_challenge_method=S256&resource=https%3A%2F%2Fmcp.example.test%2Fsse"
        )
    );
}
