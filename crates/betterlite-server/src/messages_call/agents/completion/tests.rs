#![cfg(test)]

use super::{
    Authorized, EntraResolver as _, Options, RegisteredA2aAgent, RegistryInput,
    resolve_agent_config, validate_environment,
};
use crate::routes::tests::{empty_config, state_for};
use betterlite_azure::azure_client_secret::transport::{HttpReply, HttpRequest, Transport};
use betterlite_azure::azure_username_password::transport::{self, Transport as PasswordTransport};
use betterlite_azure::oidc_exchange::transport as exchange;
use betterlite_foundry::credentials::AZURE_AI_AGENTS_SCOPE;
use secrecy::{ExposeSecret as _, SecretString};
use std::collections::BTreeMap;
use std::fmt::Debug;
use std::io;
use std::sync::Arc;

struct Controlled;
impl exchange::Transport for Controlled {
    fn post_form(
        &self,
        _url: &str,
        form: &[(String, SecretString)],
    ) -> io::Result<exchange::HttpReply> {
        assert!(form.iter().any(|(name, value)| {
            name == "client_assertion" && value.expose_secret() == "agent-assertion"
        }));
        Ok(exchange::HttpReply {
            status: 200,
            body: SecretString::from(r#"{"access_token":"exchanged","expires_in":3600}"#),
        })
    }
}
fn reply(body: &str) -> HttpReply {
    HttpReply {
        status: 200,
        body: SecretString::from(body.to_owned()),
    }
}
fn discover(tenant: &str) -> HttpReply {
    let base = format!("https://login.microsoftonline.com/{tenant}/oauth2/v2.0");
    reply(&format!(
        r#"{{"authorization_endpoint":"{base}/authorize","token_endpoint":"{base}/token"}}"#
    ))
}

enum Grant {
    ClientSecret,
    Password,
}

impl Grant {
    fn answer(&self, url: &str, fields: &[(String, String)], request: &dyn Debug) -> HttpReply {
        let (tenant, secret) = match self {
            Self::ClientSecret => ("tenant", "agent-client-secret"),
            Self::Password => ("organizations", "agent-password"),
        };
        assert!(url.contains(&format!("/{tenant}/")));
        if url.contains("openid-configuration") {
            return discover(tenant);
        }
        assert!(!format!("{request:?}").contains(secret));
        let form = fields
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str()))
            .collect::<BTreeMap<_, _>>();
        match self {
            Self::ClientSecret => {
                assert_eq!(form["grant_type"], "client_credentials");
                assert_eq!(form["client_id"], "client");
                assert_eq!(form["client_secret"], secret);
                assert_eq!(form["scope"], AZURE_AI_AGENTS_SCOPE);
                reply(r#"{"access_token":"issued","expires_in":3600,"token_type":"Bearer"}"#)
            }
            Self::Password => {
                assert_eq!(form["grant_type"], "password");
                assert_eq!(form["client_id"], "agent");
                assert_eq!(form["username"], "user@example.com");
                assert_eq!(form["password"], secret);
                assert!(
                    form["scope"]
                        .split_whitespace()
                        .any(|scope| scope == "custom/.default")
                );
                reply(
                    r#"{"access_token":"issued","expires_in":3600,"id_token_claims":{"aud":"agent","iss":"https://login.microsoftonline.com/tenant/v2.0","sub":"subject","tid":"tenant","preferred_username":"user@example.com"},"client_info":"eyJ1aWQiOiJ1aWQiLCJ1dGlkIjoidXRpZCJ9"}"#,
                )
            }
        }
    }
}

impl Transport for Controlled {
    fn send(&self, request: &HttpRequest) -> io::Result<HttpReply> {
        Ok(Grant::ClientSecret.answer(&request.url, &request.form, request))
    }
}
impl PasswordTransport for Controlled {
    fn send(&self, request: &transport::HttpRequest) -> io::Result<HttpReply> {
        if request.url.contains("/common/userrealm/") {
            return Ok(reply("{}"));
        }
        Ok(Grant::Password.answer(&request.url, &request.form, request))
    }
}

async fn authorize(params: &str, environment: &[(&str, &str)]) -> Authorized {
    let server = state_for(&empty_config());
    let variables = environment
        .iter()
        .map(|&(key, value)| (key.to_owned(), value.to_owned()));
    let live = &server.shared.live_secrets;
    live.environment.lock().await.extend(variables);
    let agent = RegisteredA2aAgent {
        agent_card_params: serde_json::from_str(r#"{"url":"https://example.org/agent"}"#).unwrap(),
        litellm_params: serde_json::from_str(params).unwrap(),
    };
    Authorized::prepare(agent, server, Arc::new(Controlled))
        .await
        .unwrap()
}

#[tokio::test]
async fn agent_client_secret_grant() {
    let params = r#"{"tenant_id":"tenant","client_id":"client","client_secret":"os.environ/AGENT_SECRET","headers":{"Authorization":"Bearer stale","X-Agent":"hello"}}"#;
    let resolver = authorize(params, &[("AGENT_SECRET", "agent-client-secret")]).await;
    let input = RegistryInput {
        agent_name: "support",
        api_base: None,
        api_key: None,
        headers: None,
    };
    let config =
        resolve_agent_config(&input, &mut Options::new(), Some(&resolver), &resolver).unwrap();
    let headers = config.headers.unwrap();
    assert!(!headers.contains_key("Authorization"));
    let wire = validate_environment(&headers, config.api_key.as_ref());
    assert_eq!(wire["Authorization"], "Bearer issued");
    assert_eq!(wire["X-Agent"], "hello");
}

#[tokio::test]
async fn agent_password_grant() {
    let params = r#"{"client_id":"agent","azure_username":"user@example.com","azure_password":"agent-password","azure_scope":"custom/.default"}"#;
    let environment = [
        ("AZURE_TENANT_ID", "host-tenant"),
        ("AZURE_CLIENT_SECRET", "host-secret"),
        ("AZURE_TOKEN_CREDENTIALS", "prod"),
    ];
    let resolver = authorize(params, &environment).await;
    let token = resolver.token(&resolver.agent.litellm_params).unwrap();
    assert_eq!(token.expose_secret(), "issued");
}

#[tokio::test]
async fn agent_oidc_grant() {
    let params =
        r#"{"tenant_id":"tenant","client_id":"client","azure_ad_token":"oidc/env/ASSERTION"}"#;
    let resolver = authorize(params, &[("ASSERTION", "agent-assertion")]).await;
    let token = resolver.token(&resolver.agent.litellm_params).unwrap();
    assert_eq!(token.expose_secret(), "exchanged");
}
