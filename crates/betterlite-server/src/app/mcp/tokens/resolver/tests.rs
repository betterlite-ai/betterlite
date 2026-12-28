#![cfg(test)]

use betterlite_http_fixture::{reply::reply, server::serve_each};
use betterlite_mcp::credential_contracts::{
    auth_config::{
        AuthConfig,
        id_jag::{ClientAuth, ClientSecretAuth, ID_JAG_SUBJECT_TOKEN_TYPE, IdJagConfig},
        oauth::{
            ClientCredentialsConfig, DEFAULT_SUBJECT_TOKEN_TYPE, TokenExchangeConfig,
            TokenExchangeProfile,
        },
    },
    header_carrier::HeaderCarrier,
    server_spec::{ServerSpec, Subject},
};
use betterlite_mcp::outbound_credentials::resolver::UpstreamCredentialProvider;
use betterlite_mcp::sso_assertions::assertion::SsoIdentityAssertion;
use secrecy::SecretString;

use crate::app::mcp::state::McpState;
use crate::routes::tests::{empty_config, state_for};

fn response(token: &str) -> Vec<u8> {
    let body = format!(r#"{{"access_token":"{token}","token_type":"Bearer","expires_in":900}}"#);
    reply("200 OK", &[], &body)
}

async fn resolve(resolver: &UpstreamCredentialProvider, subject: &Subject, server: &ServerSpec) {
    let auth = resolver.resolve_credentials(subject, server).await.unwrap();
    auth.close();
}

#[tokio::test]
async fn client_credentials_can_refresh_after_unauthorized() {
    let service = serve_each(vec![response("first"), response("second")]).unwrap();
    let mcp = McpState::shared(&state_for(&empty_config()));
    let subject = Subject {
        tenant_id: "tenant".to_owned(),
        subject_id: "amy".to_owned(),
        inbound_token: None,
    };
    let server = ServerSpec {
        server_id: "docs".to_owned(),
        resource: "https://docs.test".to_owned(),
        config: AuthConfig::ClientCredentials(ClientCredentialsConfig {
            header: HeaderCarrier::default(),
            client_id: Some("machine".to_owned()),
            client_secret: Some(SecretString::from("secret")),
            token_url: Some(format!("http://{}/token", service.address)),
            scopes: vec!["read".to_owned()],
            audience: None,
            upstream_resource: None,
            token_endpoint_auth_method: None,
        }),
    };
    let resolver = &mcp.tokens.resolver;
    let auth = resolver
        .resolve_credentials(&subject, &server)
        .await
        .unwrap();
    assert!(auth.after_unauthorized().await);
    let calls = service.finish().unwrap();
    assert_eq!(calls.len(), 2);
    assert!(calls[0].body.contains("grant_type=client_credentials"));
    assert!(calls[1].body.contains("scope=read"));
}

#[tokio::test]
async fn exchange_reuses_then_invalidates_the_on_behalf_of_token() {
    let service = serve_each(vec![response("first"), response("second")]).unwrap();
    let mcp = McpState::shared(&state_for(&empty_config()));
    let subject = Subject {
        tenant_id: "tenant".to_owned(),
        subject_id: "amy".to_owned(),
        inbound_token: Some(SecretString::from("inbound")),
    };
    let server = ServerSpec {
        server_id: "docs".to_owned(),
        resource: "https://docs.test".to_owned(),
        config: AuthConfig::TokenExchange(TokenExchangeConfig {
            header: HeaderCarrier::default(),
            client_id: Some("machine".to_owned()),
            client_secret: Some(SecretString::from("secret")),
            token_exchange_endpoint: Some(format!("http://{}/exchange", service.address)),
            scopes: Vec::new(),
            audience: Some("docs".to_owned()),
            token_endpoint_auth_method: None,
            subject_token_type: DEFAULT_SUBJECT_TOKEN_TYPE.to_owned(),
            profile: TokenExchangeProfile::Rfc8693,
        }),
    };
    let resolver = &mcp.tokens.resolver;
    resolve(resolver, &subject, &server).await;
    resolve(resolver, &subject, &server).await;
    resolver.invalidate_credentials(&subject, &server).await;
    resolve(resolver, &subject, &server).await;
    let calls = service.finish().unwrap();
    assert_eq!(calls.len(), 2);
    assert!(calls[0].body.contains("subject_token=inbound"));
    assert!(calls[1].body.contains("audience=docs"));
}

#[tokio::test]
async fn id_jag_uses_cached_sso_and_reuses_the_exchanged_token() {
    let service = serve_each(vec![response("intermediate"), response("resource")]).unwrap();
    let mcp = McpState::shared(&state_for(&empty_config()));
    let assertion = SsoIdentityAssertion {
        id_token: SecretString::from("single-sign-on"),
        refresh_token: None,
        issuer: None,
        expires_at: None,
    };
    let cache = &mcp.core.sso_assertions;
    cache.set_if_unchanged("amy", &assertion, cache.epoch());
    let subject = Subject {
        tenant_id: "tenant".to_owned(),
        subject_id: "amy".to_owned(),
        inbound_token: None,
    };
    let server = ServerSpec {
        server_id: "docs".to_owned(),
        resource: "https://docs.test".to_owned(),
        config: AuthConfig::IdJag(IdJagConfig {
            header: HeaderCarrier::default(),
            client_id: "machine".to_owned(),
            client_auth: ClientAuth::ClientSecret(ClientSecretAuth {
                client_secret: SecretString::from("secret"),
            }),
            org_token_endpoint: format!("http://{}/org", service.address),
            resource_token_endpoint: format!("http://{}/resource", service.address),
            subject_token_type: ID_JAG_SUBJECT_TOKEN_TYPE.to_owned(),
            scopes: Vec::new(),
            audience: Some("docs".to_owned()),
            resource: None,
        }),
    };
    let resolver = &mcp.tokens.resolver;
    resolve(resolver, &subject, &server).await;
    resolve(resolver, &subject, &server).await;
    let calls = service.finish().unwrap();
    assert_eq!(calls.len(), 2);
    assert!(calls[0].body.contains("subject_token=single-sign-on"));
    assert!(calls[1].body.contains("assertion=intermediate"));
}
