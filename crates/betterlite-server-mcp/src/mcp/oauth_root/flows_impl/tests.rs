#![cfg(test)]

use std::future::{Future, ready};
use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_config::sections::settings::JsonValue as ConfigJson;
use betterlite_db::mcp_stored_contracts::MCPTokenEndpointAuthMethod;
use betterlite_mcp::bridge_mint::finish::{BridgeMintReady, BridgeRefreshReady, BridgeTokenBody};
use betterlite_mcp::bridge_mint::grant::TokenResponse as MintTokenResponse;
use betterlite_mcp::gateway_dcr::oauth_error::{OauthError, OauthErrorCode};
use betterlite_mcp::oauth_identity_binding::{BindingDenied, EnforceCall};
use betterlite_mcp::oauth_state::sealed::{
    BridgeAuthorizationCode, PassthroughCodeParts, seal_passthrough_code,
};
use betterlite_mcp::redirect_trust::RedirectAllowlists;
use betterlite_mcp::server_record::MCPServer;
use betterlite_models::decisions::Json;
use chrono::{DateTime, Utc};
use secrecy::{ExposeSecret as _, SecretString};

use crate::mcp::auth_flows::{
    AuthFlows, BridgeMint, IdentityBinding, Random, TokenWrite, UpstreamForm, UserAccess,
    UserTokenStore,
};
use crate::mcp::dcr_flows::tests::testing::{
    CALLBACK, FakeClock, FakeDecryptor, FakeFaults, FakeHttp, FakeJoin, FakeStore, PROXY_BASE,
    SERVER, fixed_now, fixture, oauth_server, register_args, request, server_named,
    server_without_url, store_failure, transport_failure,
};
use crate::mcp::dcr_flows::{StoreFailure, TransportFailure, UpstreamReply};
use crate::mcp::oauth_root::flows_impl::OauthFlowsImpl;
use crate::mcp::oauth_root::tests::support::{FakeSealCipher, FixedBase};
use crate::mcp::oauth_routes::ports::{
    AuthorizeArgs, FlowError, OauthFlows as _, RequestParts, ResolveArgs, TokenArgs,
};

type TestFlows = OauthFlowsImpl<
    FakeJoin,
    FakeHttp,
    FakeFaults,
    FakeStore,
    FakeDecryptor,
    FakeJoin,
    NoUsers,
    NoBridge,
    NoBinding,
    NoForm,
    FakeFaults,
    NoTokens,
    FixedEntropy,
>;

// The B7532 collaborators the tests never reach; every call still returns a well-formed answer.
struct NoUsers;

impl UserAccess for NoUsers {
    fn session_user_id(
        &self,
        _request: &RequestParts,
    ) -> impl Future<Output = Option<String>> + Send {
        ready(None)
    }

    fn authorize_credential_user(
        &self,
        _request: &RequestParts,
        _server_id: &str,
    ) -> impl Future<Output = Option<String>> + Send {
        ready(None)
    }

    fn uses_gateway_credential(
        &self,
        _request: &RequestParts,
    ) -> impl Future<Output = bool> + Send {
        ready(false)
    }

    fn extract_user_id(
        &self,
        _request: &RequestParts,
    ) -> impl Future<Output = Option<String>> + Send {
        ready(None)
    }

    fn can_store_credential(
        &self,
        _request: &RequestParts,
        _admitted_user_id: Option<&str>,
        _server_id: &str,
    ) -> impl Future<Output = bool> + Send {
        ready(false)
    }

    fn user_can_reach(
        &self,
        _user_id: &str,
        _server_id: &str,
    ) -> impl Future<Output = Result<bool, FlowError>> + Send {
        ready(Ok(true))
    }
}

struct NoBridge;

fn bridge_unavailable() -> OauthError {
    OauthError {
        status: 500,
        error: OauthErrorCode::ServerError,
        description: "the test flow has no bridge mint".to_owned(),
    }
}

impl BridgeMint for NoBridge {
    fn prepare_mint(
        &self,
        _request: &RequestParts,
        _server: &MCPServer,
        _identity: Option<&BridgeAuthorizationCode>,
    ) -> impl Future<Output = Result<BridgeMintReady, OauthError>> + Send {
        ready(Err(bridge_unavailable()))
    }

    fn prepare_refresh(
        &self,
        _server: &MCPServer,
        _refresh_token: Option<&str>,
    ) -> impl Future<Output = Result<BridgeRefreshReady, OauthError>> + Send {
        ready(Err(bridge_unavailable()))
    }

    fn finish_mint(
        &self,
        _ready: &BridgeMintReady,
        _server: &MCPServer,
        _token_response: &MintTokenResponse,
        _now: DateTime<Utc>,
    ) -> Result<BridgeTokenBody, OauthError> {
        Err(bridge_unavailable())
    }
}

struct NoBinding;

impl IdentityBinding for NoBinding {
    fn enforce_oauth_identity_binding(
        &self,
        _call: &EnforceCall<'_>,
    ) -> impl Future<Output = Result<Option<String>, BindingDenied>> + Send {
        ready(Ok(None))
    }
}

struct NoForm;

impl UpstreamForm for NoForm {
    fn post_form(
        &self,
        _url: &str,
        _headers: &[(String, SecretString)],
        _form: &[(String, SecretString)],
    ) -> impl Future<Output = Result<UpstreamReply, TransportFailure>> + Send {
        ready(Err(transport_failure("the test flow sends no form post")))
    }
}

struct NoTokens;

impl UserTokenStore for NoTokens {
    fn store(
        &self,
        _write: &TokenWrite<'_>,
    ) -> impl Future<Output = Result<(), StoreFailure>> + Send {
        ready(Err(store_failure("the test flow stores no token")))
    }

    fn warm_cache(
        &self,
        _write: &TokenWrite<'_>,
    ) -> impl Future<Output = Result<(), StoreFailure>> + Send {
        ready(Err(store_failure("the test flow warms no cache")))
    }
}

struct FixedEntropy;

impl Random for FixedEntropy {
    fn url_safe_token(&self, _bytes: usize) -> String {
        "test-state".to_owned()
    }
}

fn test_flows() -> TestFlows {
    OauthFlowsImpl {
        dcr: fixture(),
        auth: AuthFlows {
            join: FakeJoin::default(),
            users: NoUsers,
            bridge: NoBridge,
            binding: NoBinding,
            form: NoForm,
            faults: FakeFaults::default(),
            tokens: NoTokens,
            entropy: FixedEntropy,
            base_url: Arc::new(FixedBase),
            cipher: Arc::new(FakeSealCipher),
            clock: Arc::new(FakeClock::new(fixed_now())),
            redirect_allowlists: Arc::new(RedirectAllowlists::default()),
        },
        cipher: Arc::new(FakeSealCipher),
        base_url: Arc::new(FixedBase),
    }
}

fn token_args<'flow>(request: &'flow RequestParts, server: &'flow MCPServer) -> TokenArgs<'flow> {
    TokenArgs {
        request,
        server,
        grant_type: "authorization_code",
        code: Some("raw-code"),
        redirect_uri: None,
        client_id: "caller-client",
        client_secret: None,
        code_verifier: None,
        refresh_token: None,
        scope: None,
        client_token_endpoint_auth_method: None,
    }
}

fn passthrough_parts() -> PassthroughCodeParts<'static> {
    PassthroughCodeParts {
        client_id: "client-x",
        client_secret: Some("sec-x"),
        mcp_server_id: SERVER,
        token_endpoint_auth_method: Some(MCPTokenEndpointAuthMethod::ClientSecretPost),
        upstream_code: "up-9",
    }
}

fn sealed_code() -> String {
    seal_passthrough_code(&passthrough_parts(), &FakeSealCipher)
}

#[tokio::test]
async fn resolve_returns_none_for_a_server_that_is_not_a_passthrough() {
    let flows = test_flows();
    let request = request();
    let server = oauth_server("");
    let resolved = flows
        .resolve_ephemeral_dcr_client(ResolveArgs {
            request: &request,
            server: &server,
            code_challenge: None,
            code_challenge_method: None,
            redirect_uri: CALLBACK,
        })
        .await
        .expect("a plain oauth2 server resolves to no ephemeral client");
    assert!(resolved.is_none());
}

#[tokio::test]
async fn resolve_reports_a_passthrough_server_without_an_authorization_url() {
    let flows = test_flows();
    let request = request();
    let server = server_named(SERVER, SERVER, r#","auth_type":"true_passthrough""#);
    let error = flows
        .resolve_ephemeral_dcr_client(ResolveArgs {
            request: &request,
            server: &server,
            code_challenge: None,
            code_challenge_method: None,
            redirect_uri: CALLBACK,
        })
        .await
        .expect_err("a passthrough server without an authorization url cannot mint a client");
    assert_eq!(error.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error.detail,
        Json::Text("MCP server authorization url is not set".to_owned())
    );
}

#[tokio::test]
async fn authorize_refuses_a_server_that_does_not_use_oauth() {
    let flows = test_flows();
    let request = request();
    let server = server_named(SERVER, SERVER, "");
    let error = flows
        .authorize_with_server(AuthorizeArgs {
            request: &request,
            server: &server,
            client_id: "client-1",
            redirect_uri: CALLBACK,
            state: "state-1",
            code_challenge: None,
            code_challenge_method: None,
            response_type: None,
            scope: None,
            ephemeral_dcr_client: None,
        })
        .await
        .expect_err("a server without an auth type cannot authorize");
    assert_eq!(error.status, StatusCode::BAD_REQUEST);
    assert!(matches!(
        &error.detail,
        Json::Object(fields)
            if fields.get("error") == Some(&Json::Text("server_not_oauth2".to_owned()))
    ));
}

#[tokio::test]
async fn exchange_refuses_a_grant_type_the_flow_does_not_implement() {
    let flows = test_flows();
    let request = request();
    let server = oauth_server("");
    let mut args = token_args(&request, &server);
    args.grant_type = "password";
    let error = flows
        .exchange_token_with_server(args)
        .await
        .expect_err("only authorization_code and refresh_token are supported");
    assert_eq!(error.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error.detail,
        Json::Text("Unsupported grant_type".to_owned())
    );
}

#[tokio::test]
async fn register_reports_a_server_without_an_authorization_url() {
    let flows = test_flows();
    let request = request();
    let server = server_without_url("reg-1", r#","auth_type":"oauth2""#);
    let args = register_args(&request, &server);
    let error = flows
        .register_client_with_server(args)
        .await
        .expect_err("a server with no url has no authorization endpoint to register against");
    assert_eq!(error.status, StatusCode::BAD_REQUEST);
    let Json::Text(detail) = &error.detail else {
        panic!("the endpoint detail is a plain message");
    };
    assert!(detail.contains("MCP server authorization url is not configured"));
    assert!(detail.contains("Servers with no url (OpenAPI spec or stdio)"));
}

#[tokio::test]
async fn redeem_returns_none_without_a_code() {
    let flows = test_flows();
    let server = oauth_server("");
    let redeemed = flows
        .redeem_passthrough_code(None, &server, Some("ver-1"))
        .expect("no code is not an error");
    assert!(redeemed.is_none());
}

#[tokio::test]
async fn redeem_opens_a_sealed_passthrough_code() {
    let flows = test_flows();
    let code = sealed_code();
    let server = oauth_server("");
    let opened = flows
        .redeem_passthrough_code(Some(&code), &server, Some("ver-1"))
        .expect("the sealed code opens")
        .expect("a sealed code comes back");
    assert_eq!(opened.upstream_code, "up-9");
    assert_eq!(opened.client_id.as_deref(), Some("client-x"));
    let secret = opened.client_secret.expect("the sealed secret comes back");
    assert_eq!(secret.expose_secret(), "sec-x");
    assert_eq!(
        opened.token_endpoint_auth_method.as_deref(),
        Some("client_secret_post")
    );
}

#[tokio::test]
async fn redeem_refuses_a_code_sealed_for_another_server() {
    let flows = test_flows();
    let code = sealed_code();
    let other = server_named("other-1", "other-1", r#","auth_type":"oauth2""#);
    let error = flows
        .redeem_passthrough_code(Some(&code), &other, Some("ver-1"))
        .expect_err("the sealed server id must match");
    assert_eq!(error.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error.detail,
        Json::Text("Authorization code was issued for a different MCP server".to_owned())
    );
}

#[tokio::test]
async fn redeem_requires_the_code_verifier() {
    let flows = test_flows();
    let code = sealed_code();
    let server = oauth_server("");
    let error = flows
        .redeem_passthrough_code(Some(&code), &server, None)
        .expect_err("the sealed code needs its verifier");
    assert_eq!(error.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error.detail,
        Json::Text("code_verifier is required to redeem this authorization code".to_owned())
    );
}

#[test]
fn client_supplied_redirect_uris_reads_only_a_non_empty_string_array() {
    let flows = test_flows();
    let one = ConfigJson::Array(vec![ConfigJson::String(
        "https://client.example/cb".to_owned(),
    )]);
    assert_eq!(
        flows.client_supplied_redirect_uris(Some(&one)),
        Some(vec!["https://client.example/cb".to_owned()])
    );
    assert!(flows.client_supplied_redirect_uris(None).is_none());
    let empty = ConfigJson::Array(Vec::new());
    assert!(flows.client_supplied_redirect_uris(Some(&empty)).is_none());
    let mixed = ConfigJson::Array(vec![
        ConfigJson::String("https://client.example/cb".to_owned()),
        ConfigJson::Bool(true),
    ]);
    assert!(flows.client_supplied_redirect_uris(Some(&mixed)).is_none());
    let blank = ConfigJson::Array(vec![ConfigJson::String(String::new())]);
    assert!(flows.client_supplied_redirect_uris(Some(&blank)).is_none());
}

#[test]
fn client_supplied_redirect_uris_keeps_a_list_over_the_stored_contract_cap() {
    let flows = test_flows();
    let long = "a".repeat(600_000);
    let value = ConfigJson::Array(vec![
        ConfigJson::String(long.clone()),
        ConfigJson::String(long),
    ]);
    let uris = flows
        .client_supplied_redirect_uris(Some(&value))
        .expect("a valid list survives whatever its size");
    assert_eq!(uris.len(), 2);
    assert_eq!(uris.first().map(String::len), Some(600_000));
}

#[test]
fn the_request_base_url_comes_from_the_configured_base() {
    let flows = test_flows();
    let request = request();
    assert_eq!(flows.request_base_url(&request), PROXY_BASE);
}
