#![cfg(test)]

use super::support::{FailingDiscovery, clients, record, request};
use crate::mcp::debug::auth_diagnostics::MCPAuthDiagnostics;
use crate::mcp::upstream_auth::Headers;
use crate::mcp::upstream_client::resolution::Resolution;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_mcp::credential_contracts::auth_spec::AuthResolution;
use betterlite_mcp::credential_contracts::errors::{CredError, CredResult, Unauthorized};
use betterlite_mcp::credential_contracts::server_spec::Subject;
use betterlite_mcp::outbound_credentials::adapter::to_server_spec;
use betterlite_mcp::outbound_credentials::collaborators::{
    BoxFuture, ClientCredentialsSource, CredentialRequest, ExchangeRequest, OAuthToken,
    OAuthTokenStore, TokenExchanger, TokenStoreUnavailable,
};
use betterlite_mcp::request_context::McpContext;
use rstest::rstest;
use secrecy::SecretString;
use std::collections::BTreeMap;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

struct Tokens {
    result: CredResult<OAuthToken>,
    calls: AtomicUsize,
}
impl TokenExchanger for Tokens {
    fn exchange<'call>(
        &'call self,
        _request: ExchangeRequest<'call>,
    ) -> BoxFuture<'call, CredResult<OAuthToken>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { self.result.clone() })
    }
    fn invalidate<'call>(&'call self, _request: ExchangeRequest<'call>) -> BoxFuture<'call, ()> {
        Box::pin(async {})
    }
}
impl ClientCredentialsSource for Tokens {
    fn get<'call>(
        &'call self,
        _request: CredentialRequest<'call>,
    ) -> BoxFuture<'call, CredResult<OAuthToken>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { self.result.clone() })
    }
    fn refetch<'call>(
        &'call self,
        _request: CredentialRequest<'call>,
        _token: &'call SecretString,
    ) -> BoxFuture<'call, Option<SecretString>> {
        Box::pin(async { None })
    }
}
impl OAuthTokenStore for Tokens {
    fn fetch<'call>(
        &'call self,
        _user_id: &'call str,
        _server_id: &'call str,
    ) -> BoxFuture<'call, Result<Option<OAuthToken>, TokenStoreUnavailable>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok(self.result.clone().ok()) })
    }
}
fn tokens() -> Arc<Tokens> {
    Arc::new(Tokens {
        result: Ok(OAuthToken {
            access_token: SecretString::from("minted"),
            expires_at: None,
            scopes: Vec::new(),
        }),
        calls: AtomicUsize::new(0),
    })
}
fn user() -> UserAPIKeyAuth {
    UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::from([(
        "user_id".to_owned(),
        JsonData::String("alice".to_owned()),
    )])))
    .unwrap()
}

#[rstest]
#[case::exchange(
    r#","auth_type":"oauth2_token_exchange""#,
    AuthResolution::TokenExchange
)]
#[case::stored(
    r#","auth_type":"oauth2","oauth2_flow":"authorization_code""#,
    AuthResolution::StoredUserToken
)]
#[case::m2m(r#","auth_type":"oauth2","oauth2_flow":"client_credentials","client_id":"id","client_secret":"secret","token_url":"https://idp.test/token""#, AuthResolution::ClientCredentials)]
#[tokio::test]
async fn resolver_keeps_minted_header_and_records_source(
    #[case] fields: &str,
    #[case] source: AuthResolution,
) {
    let server = record(fields);
    let minted = tokens();
    let mut manager = clients(&server);
    let collaborators = &mut manager.services.credentials.collaborators;
    collaborators.oauth_token_store = Arc::<Tokens>::clone(&minted);
    collaborators.token_exchanger = Arc::<Tokens>::clone(&minted);
    collaborators.client_credentials_source = minted;
    let spec = to_server_spec(&server).unwrap().unwrap();
    let input = Resolution {
        server: &server,
        spec: &spec,
        subject: Subject {
            tenant_id: "team".to_owned(),
            subject_id: "alice".to_owned(),
            inbound_token: Some(SecretString::from("subject")),
        },
        root_path: "",
    };
    let mut headers = Headers::from([
        ("aUtHoRiZaTiOn".to_owned(), SecretString::from("injected")),
        ("Other".to_owned(), SecretString::from("keep")),
    ]);
    let mut context = McpContext::default();
    context.request_scope.insert(MCPAuthDiagnostics::default());
    let resolved = manager
        .resolve_v2_auth(input, &mut headers, &mut context)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(resolved.header_name(), Some("Authorization"));
    assert!(!headers.contains_key("aUtHoRiZaTiOn"));
    assert!(headers.contains_key("Other"));
    assert_eq!(
        context
            .request_scope
            .get::<MCPAuthDiagnostics>()
            .unwrap()
            .resolution(),
        source
    );
}

#[tokio::test]
async fn unauthorized_exchange_carries_claims_and_failed_diagnostic() {
    let server = record(r#","auth_type":"oauth2_token_exchange""#);
    let mut manager = clients(&server);
    manager.services.credentials.collaborators.token_exchanger = Arc::new(Tokens {
        result: Err(CredError::Unauthorized(Unauthorized {
            detail: "step up".to_owned(),
            claims: Some("claims".to_owned()),
            www_authenticate: None,
            body: None,
        })),
        calls: AtomicUsize::new(0),
    });
    let mut input = request(&server);
    input.subject_token = Some(SecretString::from("subject"));
    input.caller.root_path = "/proxy";
    let mut context = McpContext::default();
    context.request_scope.insert(MCPAuthDiagnostics::default());
    let failure = manager
        .create_client(&mut input, &mut context)
        .await
        .err()
        .unwrap()
        .response();
    assert_eq!(failure.status_code, 401);
    let challenge = &failure.headers["www-authenticate"];
    assert!(challenge.contains("/proxy/.well-known/oauth-protected-resource/mcp/sample"));
    assert!(challenge.contains("insufficient_claims"));
    assert!(challenge.contains("claims=\"Y2xhaW1z\""));
    assert_eq!(
        context
            .request_scope
            .get::<MCPAuthDiagnostics>()
            .unwrap()
            .resolution(),
        AuthResolution::Failed
    );
}

#[tokio::test]
async fn stored_token_challenge_and_existence_check_share_provider() {
    let server = record(r#","auth_type":"oauth2","oauth2_flow":"authorization_code""#);
    let mut manager = clients(&server);
    let principal = user();
    let mut input = request(&server);
    input.caller.auth = Some(&principal);
    assert!(
        !manager
            .has_user_oauth_token(&server, &input.caller)
            .await
            .unwrap()
    );
    let response = manager
        .create_client(&mut input, &mut McpContext::default())
        .await
        .err()
        .unwrap()
        .response();
    assert_eq!(response.status_code, 401);
    assert_eq!(
        response.headers["www-authenticate"],
        "Bearer resource_metadata=\"/.well-known/oauth-protected-resource/mcp/sample\""
    );
    manager.services.credentials.collaborators.oauth_token_store = tokens();
    assert!(
        manager
            .has_user_oauth_token(&server, &input.caller)
            .await
            .unwrap()
    );
    let no_spec = record(r#","auth_type":"aws_sigv4""#);
    assert!(
        !manager
            .has_user_oauth_token(&no_spec, &input.caller)
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn preflight_obeys_subject_gates_and_resolves_once() {
    let server = record(r#","auth_type":"oauth2_token_exchange""#);
    let mut manager = clients(&server);
    let minted = tokens();
    manager.services.credentials.collaborators.token_exchanger = Arc::<Tokens>::clone(&minted);
    let input = request(&server);
    manager
        .preflight_token_exchange(&server, None, &input.caller)
        .await
        .unwrap();
    assert_eq!(minted.calls.load(Ordering::SeqCst), 0);
    let headers = Headers::from([(
        "Authorization".to_owned(),
        SecretString::from("Bearer subject"),
    )]);
    manager
        .preflight_token_exchange(&server, Some(&headers), &input.caller)
        .await
        .unwrap();
    assert_eq!(minted.calls.load(Ordering::SeqCst), 1);
    let gateway = Headers::from([(
        "Authorization".to_owned(),
        SecretString::from("Bearer sk-gateway"),
    )]);
    assert_eq!(
        manager
            .preflight_token_exchange(&server, Some(&gateway), &input.caller)
            .await
            .unwrap_err()
            .response()
            .status_code,
        401
    );
    assert_eq!(minted.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn id_jag_without_assertion_is_a_public_precondition_error() {
    let server = record(
        r#","auth_type":"oauth2_id_jag","client_id":"id","client_secret":"secret","token_exchange_endpoint":"https://idp.test/token","id_jag_resource_token_endpoint":"https://resource.test/token""#,
    );
    let manager = clients(&server);
    let principal = user();
    let mut input = request(&server);
    input.caller.auth = Some(&principal);
    let error = manager
        .preflight_token_exchange(&server, None, &input.caller)
        .await
        .unwrap_err();
    assert_eq!(error.response().status_code, 412);
    assert!(error.response().headers.is_empty());
}

#[tokio::test]
async fn preflight_skips_discovery_for_inapplicable_auth() {
    let server = record(r#","auth_type":"oauth2_token_exchange""#);
    let mut manager = clients(&server);
    let input = request(&server);
    let headers = Headers::from([(
        "Authorization".to_owned(),
        SecretString::from("Bearer subject"),
    )]);
    manager.services.discovery = Box::new(FailingDiscovery);
    assert_eq!(
        manager
            .preflight_token_exchange(&server, Some(&headers), &input.caller)
            .await
            .unwrap_err()
            .response()
            .status_code,
        503
    );
    manager
        .preflight_token_exchange(&record(""), Some(&headers), &input.caller)
        .await
        .unwrap();
    let jag = record(r#","auth_type":"oauth2_id_jag""#);
    manager
        .preflight_token_exchange(&jag, Some(&headers), &input.caller)
        .await
        .unwrap();
}
