#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_mcp::credential_contracts::auth_config::AuthConfig;
use betterlite_mcp::credential_contracts::auth_config::id_jag::{ClientAuth, ClientSecretAuth};
use betterlite_mcp::credential_contracts::auth_config::oauth::{
    ClientCredentialsConfig, TokenExchangeConfig,
};
use betterlite_mcp::credential_contracts::errors::CredError;
use betterlite_mcp::credential_contracts::header_carrier::HeaderCarrier;
use betterlite_mcp::credential_contracts::server_spec::ServerSpec;
use betterlite_mcp::outbound_credentials::collaborators::{CredentialRequest, ExchangeRequest};
use secrecy::SecretString;

use crate::app::mcp::state::McpState;
use crate::routes::tests::{empty_config, state_for};

// each collaborator fails on its own first step, never with the Null "not wired" error
#[tokio::test]
async fn the_resolver_exchanges_through_build_token_exchanger() {
    let state = state_for(&empty_config());
    let mcp = McpState::shared(&state);
    let config = TokenExchangeConfig::default();
    let server = ServerSpec {
        server_id: "server-1".to_owned(),
        resource: "https://mcp.example.test/mcp".to_owned(),
        config: AuthConfig::TokenExchange(config.clone()),
    };
    let subject_token = SecretString::from("subject-token");
    let request = ExchangeRequest {
        subject_token: &subject_token,
        server: &server,
        config: &config,
        tenant_id: "",
    };
    let exchanger = &mcp.tokens.resolver.collaborators.token_exchanger;
    let error = exchanger.exchange(request).await.err().unwrap();
    assert_eq!(
        error,
        CredError::PreconditionRequired(
            "token exchange endpoint is not configured for this server".to_owned()
        )
    );
}

#[tokio::test]
async fn the_resolver_posts_to_the_token_endpoint() {
    let state = state_for(&empty_config());
    let mcp = McpState::shared(&state);
    let client_auth = ClientAuth::ClientSecret(ClientSecretAuth {
        client_secret: SecretString::from("client-secret"),
    });
    let endpoint = &mcp.tokens.resolver.collaborators.token_endpoint;
    let error = endpoint
        .fetch("not a url", "client-1", &BTreeMap::new(), &client_auth)
        .await
        .err()
        .unwrap();
    assert_eq!(
        error,
        CredError::UpstreamUnavailable(
            "token exchange failed: token endpoint unreachable (InvalidUrl)".to_owned()
        )
    );
}

#[tokio::test]
async fn the_resolver_runs_the_client_credentials_grant() {
    let state = state_for(&empty_config());
    let mcp = McpState::shared(&state);
    let config = ClientCredentialsConfig {
        header: HeaderCarrier::default(),
        client_id: Some("client-1".to_owned()),
        client_secret: Some(SecretString::from("client-secret")),
        token_url: Some("not a url".to_owned()),
        scopes: Vec::new(),
        audience: None,
        upstream_resource: None,
        token_endpoint_auth_method: None,
    };
    let request = CredentialRequest {
        server_id: "server-1",
        config: &config,
    };
    let source = &mcp.tokens.resolver.collaborators.client_credentials_source;
    let error = source.get(request).await.err().unwrap();
    assert_eq!(
        error,
        CredError::UpstreamUnavailable("OAuth2 token endpoint unreachable: InvalidUrl".to_owned())
    );
}
