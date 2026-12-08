#![cfg(test)]

use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_mcp::credential_contracts::token_endpoint_auth::TokenEndpointAuthMethod;
use betterlite_mcp::server_record::MCPServer;
use betterlite_models::decisions::Json;
use rstest::rstest;
use secrecy::ExposeSecret as _;

use super::{
    EPHEMERAL_CLIENT_MAX_ENTRIES, EPHEMERAL_CLIENT_TTL_SECONDS, EphemeralDcrClient,
    mint_ephemeral_client, resolve_ephemeral_client,
};
use crate::mcp::dcr_flows::tests::testing::{
    CALLBACK, FakeClock, FakeFaults, FakeHttp, Fixture, PROXY_BASE, SERVER, clocked, fixed_now,
    fixture, json, request, server, transport_failure, upstream,
};
use crate::mcp::oauth_routes::ports::ResolveArgs;

const AUTH_URL: &str = "https://idp.example.test/authorize";
const REGISTRATION_URL: &str = "https://idp.example.test/register";
const MINT_BODY: &str = r#"{"client_id":"minted-client","client_secret":"minted-secret","token_endpoint_auth_method":"client_secret_post","redirect_uris":["https://proxy.example.test/callback"]}"#;

fn registration_server() -> MCPServer {
    server(
        SERVER,
        &format!(
            r#","auth_type":"true_passthrough","authorization_url":"{AUTH_URL}","registration_url":"{REGISTRATION_URL}""#
        ),
    )
}

fn minting_fixture() -> Fixture {
    let mut flows = fixture();
    flows.http = FakeHttp::default().with_body(MINT_BODY);
    flows
}

#[tokio::test]
async fn mint_returns_none_without_a_registration_url() {
    let flows = minting_fixture();
    let server = server(
        SERVER,
        &format!(r#","auth_type":"true_passthrough","authorization_url":"{AUTH_URL}""#),
    );
    let minted = mint_ephemeral_client(&flows, PROXY_BASE, &server)
        .await
        .unwrap();
    assert!(minted.is_none());
    assert!(flows.http.calls.entries().is_empty());
}

#[tokio::test]
async fn mint_posts_litellms_registration_body() {
    let flows = minting_fixture();
    let minted = mint_ephemeral_client(&flows, PROXY_BASE, &registration_server())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(minted.client_id, "minted-client");
    assert_eq!(
        minted.token_endpoint_auth_method,
        Some(TokenEndpointAuthMethod::ClientSecretPost)
    );
    assert_eq!(
        minted
            .client_secret
            .as_ref()
            .map(|secret| secret.expose_secret().to_owned()),
        Some("minted-secret".to_owned())
    );
    assert_eq!(
        flows.http.calls.entries(),
        vec![format!(
            r#"post {REGISTRATION_URL} {{"client_name":"{SERVER}","redirect_uris":["https://proxy.example.test/callback"],"grant_types":["authorization_code","refresh_token"],"response_types":["code"],"token_endpoint_auth_method":"none"}}"#
        )]
    );
}

#[tokio::test]
async fn mint_caches_one_client_per_server_and_origin() {
    let mut flows = minting_fixture();
    flows.http = FakeHttp::default()
        .with_body(MINT_BODY)
        .with_body(MINT_BODY);
    let server = registration_server();
    let first = mint_ephemeral_client(&flows, PROXY_BASE, &server)
        .await
        .unwrap();
    assert_eq!(first.unwrap().client_id, "minted-client");
    let second = mint_ephemeral_client(&flows, PROXY_BASE, &server)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(second.client_id, "minted-client");
    assert_eq!(flows.http.calls.entries().len(), 1);
    let other = mint_ephemeral_client(&flows, "https://other.example.test", &server)
        .await
        .unwrap();
    assert!(other.is_some());
    assert_eq!(flows.http.calls.entries().len(), 2);
}

#[tokio::test]
async fn mint_serves_the_cache_within_its_ttl_and_drops_it_after() {
    let clock = Arc::new(FakeClock::new(fixed_now()));
    let mut flows = clocked(&clock);
    flows.http = FakeHttp::default()
        .with_body(MINT_BODY)
        .with_body(MINT_BODY);
    let server = registration_server();
    let first = mint_ephemeral_client(&flows, PROXY_BASE, &server)
        .await
        .unwrap();
    assert!(first.is_some());
    clock.advance(EPHEMERAL_CLIENT_TTL_SECONDS);
    let within_ttl = mint_ephemeral_client(&flows, PROXY_BASE, &server)
        .await
        .unwrap();
    assert!(within_ttl.is_some());
    assert_eq!(flows.http.calls.entries().len(), 1);
    clock.advance(1);
    let expired = mint_ephemeral_client(&flows, PROXY_BASE, &server)
        .await
        .unwrap();
    assert!(expired.is_some());
    assert_eq!(flows.http.calls.entries().len(), 2);
}

#[tokio::test]
async fn mint_is_single_flight_per_server() {
    let mut flows = fixture();
    flows.http = FakeHttp::default().with_body(MINT_BODY).yielding();
    let server = registration_server();
    let (first, second) = tokio::join!(
        mint_ephemeral_client(&flows, PROXY_BASE, &server),
        mint_ephemeral_client(&flows, PROXY_BASE, &server),
    );
    assert_eq!(first.unwrap().unwrap().client_id, "minted-client");
    assert_eq!(second.unwrap().unwrap().client_id, "minted-client");
    assert_eq!(flows.http.calls.entries().len(), 1);
}

#[rstest]
#[case::basic(
    "client_secret_basic",
    Some(TokenEndpointAuthMethod::ClientSecretBasic)
)]
#[case::post("client_secret_post", Some(TokenEndpointAuthMethod::ClientSecretPost))]
#[case::unknown("private_key_jwt", None)]
#[case::none("none", None)]
#[tokio::test]
async fn mint_normalizes_the_auth_method(
    #[case] method: &str,
    #[case] expected: Option<TokenEndpointAuthMethod>,
) {
    let mut flows = fixture();
    flows.http = FakeHttp::default().with_body(&format!(
        r#"{{"client_id":"minted","token_endpoint_auth_method":"{method}"}}"#
    ));
    let minted = mint_ephemeral_client(&flows, PROXY_BASE, &registration_server())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(minted.token_endpoint_auth_method, expected);
}

#[rstest]
#[case::no_client_id("{}")]
#[case::empty_client_id(r#"{"client_id":""}"#)]
#[case::not_json("not json")]
#[case::client_id_not_text(r#"{"client_id":5}"#)]
#[tokio::test]
async fn mint_answers_502_for_an_unusable_reply(#[case] body: &str) {
    let mut flows = fixture();
    flows.http = FakeHttp::default().with_body(body);
    let error = mint_ephemeral_client(&flows, PROXY_BASE, &registration_server())
        .await
        .unwrap_err();
    assert_eq!(error.status, StatusCode::BAD_GATEWAY);
    assert_eq!(
        error.detail,
        Json::Text("MCP upstream registration endpoint returned no usable client_id".to_owned())
    );
}

#[tokio::test]
async fn mint_passes_an_upstream_rejection_through() {
    let mut flows = fixture();
    flows.http = FakeHttp::default().with_reply(upstream(401, r#"{"error":"invalid_client"}"#));
    flows.faults = FakeFaults::rejecting(401, json(r#"{"error":"invalid_client"}"#));
    let error = mint_ephemeral_client(&flows, PROXY_BASE, &registration_server())
        .await
        .unwrap_err();
    assert_eq!(error.status, StatusCode::UNAUTHORIZED);
    assert_eq!(error.detail, json(r#"{"error":"invalid_client"}"#));
    assert_eq!(
        flows.faults.calls.entries(),
        vec![format!("reject 401 {SERVER}")]
    );
}

#[tokio::test]
async fn mint_reports_a_transport_failure_as_502() {
    let mut flows = fixture();
    flows.http = FakeHttp::default().with_failure(transport_failure("connection refused"));
    let error = mint_ephemeral_client(&flows, PROXY_BASE, &registration_server())
        .await
        .unwrap_err();
    assert_eq!(error.status, StatusCode::BAD_GATEWAY);
    assert_eq!(error.detail, Json::Text("connection refused".to_owned()));
}

#[rstest]
#[case::plain_oauth2(r#","auth_type":"oauth2""#, false)]
#[case::oauth_delegate_bridge(r#","auth_type":"oauth_delegate","dcr_bridge":true"#, false)]
#[case::oauth_delegate(r#","auth_type":"oauth_delegate""#, true)]
#[case::true_passthrough(r#","auth_type":"true_passthrough""#, true)]
#[case::true_passthrough_bridge(r#","auth_type":"true_passthrough","dcr_bridge":true"#, true)]
#[tokio::test]
async fn resolve_mints_only_for_the_client_forwarded_modes(
    #[case] extra: &str,
    #[case] mints: bool,
) {
    let server = server(
        SERVER,
        &format!(
            r#"{extra},"authorization_url":"{AUTH_URL}","registration_url":"{REGISTRATION_URL}""#
        ),
    );
    let flows = minting_fixture();
    let request = request();
    let args = ResolveArgs {
        request: &request,
        server: &server,
        code_challenge: Some("challenge"),
        code_challenge_method: Some("S256"),
        redirect_uri: CALLBACK,
    };
    let minted = resolve_ephemeral_client(&flows, args, PROXY_BASE)
        .await
        .unwrap();
    assert_eq!(minted.is_some(), mints);
    assert_eq!(!flows.http.calls.entries().is_empty(), mints);
}

#[tokio::test]
async fn resolve_requires_the_authorization_url() {
    let server = server(
        SERVER,
        &format!(r#","auth_type":"true_passthrough","registration_url":"{REGISTRATION_URL}""#),
    );
    let flows = minting_fixture();
    let request = request();
    let args = ResolveArgs {
        request: &request,
        server: &server,
        code_challenge: Some("challenge"),
        code_challenge_method: Some("S256"),
        redirect_uri: CALLBACK,
    };
    let error = resolve_ephemeral_client(&flows, args, PROXY_BASE)
        .await
        .unwrap_err();
    assert_eq!(error.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error.detail,
        Json::Text("MCP server authorization url is not set".to_owned())
    );
    assert!(flows.http.calls.entries().is_empty());
}

#[rstest]
#[case::no_challenge(None, Some("S256"))]
#[case::plain_method(Some("challenge"), Some("plain"))]
#[case::no_method(Some("challenge"), None)]
#[tokio::test]
async fn resolve_requires_s256(#[case] challenge: Option<&str>, #[case] method: Option<&str>) {
    let server = registration_server();
    let flows = minting_fixture();
    let request = request();
    let mut args = ResolveArgs {
        request: &request,
        server: &server,
        code_challenge: Some("challenge"),
        code_challenge_method: Some("S256"),
        redirect_uri: CALLBACK,
    };
    args.code_challenge = challenge;
    args.code_challenge_method = method;
    let error = resolve_ephemeral_client(&flows, args, PROXY_BASE)
        .await
        .unwrap_err();
    assert_eq!(error.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error.detail,
        Json::Text(
            "This server requires PKCE: send code_challenge with code_challenge_method=S256 on the authorization request"
                .to_owned()
        )
    );
    assert!(flows.http.calls.entries().is_empty());
}

#[tokio::test]
async fn resolve_rejects_an_untrusted_redirect_before_minting() {
    let server = registration_server();
    let flows = minting_fixture();
    let request = request();
    let mut args = ResolveArgs {
        request: &request,
        server: &server,
        code_challenge: Some("challenge"),
        code_challenge_method: Some("S256"),
        redirect_uri: CALLBACK,
    };
    args.redirect_uri = "https://evil.example.test/callback";
    let error = resolve_ephemeral_client(&flows, args, PROXY_BASE)
        .await
        .unwrap_err();
    assert_eq!(error.status, StatusCode::BAD_REQUEST);
    let Json::Object(detail) = error.detail else {
        panic!("the redirect rejection detail is an object");
    };
    assert_eq!(
        detail.get("error"),
        Some(&Json::Text("invalid_request".to_owned()))
    );
    assert_eq!(
        detail.get("redirect_uri"),
        Some(&Json::Text("https://evil.example.test/callback".to_owned()))
    );
    assert!(flows.http.calls.entries().is_empty());
}

#[tokio::test]
async fn resolve_accepts_the_gateway_callback() {
    let server = registration_server();
    let flows = minting_fixture();
    let request = request();
    let args = ResolveArgs {
        request: &request,
        server: &server,
        code_challenge: Some("challenge"),
        code_challenge_method: Some("S256"),
        redirect_uri: CALLBACK,
    };
    assert_eq!(args.redirect_uri, CALLBACK);
    let minted = resolve_ephemeral_client(&flows, args, PROXY_BASE)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(minted.client_id, "minted-client");
}

#[tokio::test]
async fn mint_prunes_idle_server_locks() {
    let mut flows = minting_fixture();
    flows.http = FakeHttp::default()
        .with_body(MINT_BODY)
        .with_body(MINT_BODY);
    let first = mint_ephemeral_client(&flows, PROXY_BASE, &registration_server())
        .await
        .unwrap();
    assert!(first.is_some());
    let second_server = server(
        "test-oauth-2",
        &format!(
            r#","auth_type":"true_passthrough","authorization_url":"{AUTH_URL}","registration_url":"{REGISTRATION_URL}""#
        ),
    );
    let second = mint_ephemeral_client(&flows, PROXY_BASE, &second_server)
        .await
        .unwrap();
    assert!(second.is_some());
    let locks = flows
        .mint
        .locks
        .lock()
        .expect("the lock registry is not poisoned");
    assert_eq!(locks.len(), 1);
    assert!(locks.contains_key("test-oauth-2"));
    drop(locks);
}

#[tokio::test]
async fn mint_names_the_client_after_the_server_name() {
    let flows = minting_fixture();
    let server = server(
        SERVER,
        &format!(
            r#","server_name":"Display Name","auth_type":"true_passthrough","registration_url":"{REGISTRATION_URL}""#
        ),
    );
    mint_ephemeral_client(&flows, PROXY_BASE, &server)
        .await
        .unwrap();
    assert_eq!(
        flows.http.calls.entries(),
        vec![format!(
            r#"post {REGISTRATION_URL} {{"client_name":"Display Name","redirect_uris":["https://proxy.example.test/callback"],"grant_types":["authorization_code","refresh_token"],"response_types":["code"],"token_endpoint_auth_method":"none"}}"#
        )]
    );
}

#[tokio::test]
async fn mint_falls_back_to_the_server_id_for_an_empty_name() {
    let flows = minting_fixture();
    let server = server(
        SERVER,
        &format!(
            r#","server_name":"","auth_type":"true_passthrough","registration_url":"{REGISTRATION_URL}""#
        ),
    );
    mint_ephemeral_client(&flows, PROXY_BASE, &server)
        .await
        .unwrap();
    assert_eq!(
        flows.http.calls.entries(),
        vec![format!(
            r#"post {REGISTRATION_URL} {{"client_name":"{SERVER}","redirect_uris":["https://proxy.example.test/callback"],"grant_types":["authorization_code","refresh_token"],"response_types":["code"],"token_endpoint_auth_method":"none"}}"#
        )]
    );
}

#[tokio::test]
async fn mint_keeps_a_live_cache_entry_when_another_origin_mints() {
    let clock = Arc::new(FakeClock::new(fixed_now()));
    let mut flows = clocked(&clock);
    flows.http = FakeHttp::default()
        .with_body(MINT_BODY)
        .with_body(MINT_BODY);
    let server = registration_server();
    mint_ephemeral_client(&flows, PROXY_BASE, &server)
        .await
        .unwrap();
    mint_ephemeral_client(&flows, "https://other.example.test", &server)
        .await
        .unwrap();
    let again = mint_ephemeral_client(&flows, PROXY_BASE, &server)
        .await
        .unwrap();
    assert_eq!(again.unwrap().client_id, "minted-client");
    assert_eq!(flows.http.calls.entries().len(), 2);
}

#[tokio::test]
async fn mint_drops_a_cache_entry_when_its_ttl_expires_at_a_store() {
    let clock = Arc::new(FakeClock::new(fixed_now()));
    let mut flows = clocked(&clock);
    flows.http = FakeHttp::default()
        .with_body(MINT_BODY)
        .with_body(MINT_BODY)
        .with_body(MINT_BODY);
    let server = registration_server();
    mint_ephemeral_client(&flows, PROXY_BASE, &server)
        .await
        .unwrap();
    clock.advance(EPHEMERAL_CLIENT_TTL_SECONDS);
    mint_ephemeral_client(&flows, "https://other.example.test", &server)
        .await
        .unwrap();
    mint_ephemeral_client(&flows, PROXY_BASE, &server)
        .await
        .unwrap();
    assert_eq!(flows.http.calls.entries().len(), 3);
}

fn seed_cache(flows: &Fixture, count: usize) {
    let client = EphemeralDcrClient {
        client_id: "seeded-client".to_owned(),
        client_secret: None,
        token_endpoint_auth_method: None,
    };
    let now = fixed_now();
    for index in 0..count {
        flows
            .mint
            .store(&format!("seed-{index}"), client.clone(), now);
    }
}

#[test]
fn mint_keeps_the_cache_at_its_entry_cap() {
    let flows = fixture();
    seed_cache(&flows, EPHEMERAL_CLIENT_MAX_ENTRIES);
    flows.mint.store(
        "extra",
        EphemeralDcrClient {
            client_id: "extra-client".to_owned(),
            client_secret: None,
            token_endpoint_auth_method: None,
        },
        fixed_now(),
    );
    let entries = flows
        .mint
        .entries
        .lock()
        .expect("the mint cache is not poisoned");
    assert_eq!(entries.len(), EPHEMERAL_CLIENT_MAX_ENTRIES);
    assert!(!entries.contains_key("seed-0"));
    drop(entries);
}

#[tokio::test]
async fn resolve_returns_none_for_an_oauth_delegate_bridge() {
    let server = server(
        SERVER,
        &format!(
            r#","auth_type":"oauth_delegate","dcr_bridge":true,"authorization_url":"{AUTH_URL}","registration_url":"{REGISTRATION_URL}""#
        ),
    );
    let flows = minting_fixture();
    let request = request();
    let args = ResolveArgs {
        request: &request,
        server: &server,
        code_challenge: Some("challenge"),
        code_challenge_method: Some("S256"),
        redirect_uri: CALLBACK,
    };
    let minted = resolve_ephemeral_client(&flows, args, PROXY_BASE)
        .await
        .unwrap();
    assert!(minted.is_none());
    assert!(flows.http.calls.entries().is_empty());
}
