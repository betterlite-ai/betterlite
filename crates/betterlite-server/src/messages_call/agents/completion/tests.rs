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
use std::io;
use std::sync::Arc;

struct Controlled;
impl exchange::Transport for Controlled {
    fn post_form(
        &self,
        _url: &str,
        _form: &[(String, SecretString)],
    ) -> io::Result<exchange::HttpReply> {
        panic!("an explicit grant must not run an OIDC exchange")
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
impl Transport for Controlled {
    fn send(&self, request: &HttpRequest) -> io::Result<HttpReply> {
        assert!(request.url.contains("/tenant/"));
        if request.url.contains("openid-configuration") {
            return Ok(discover("tenant"));
        }
        let form = BTreeMap::from_iter(request.form.clone());
        assert_eq!(form["client_id"], "client");
        assert_eq!(form["client_secret"], "agent-client-secret");
        assert_eq!(form["scope"], AZURE_AI_AGENTS_SCOPE);
        assert!(!format!("{request:?}").contains("agent-client-secret"));
        Ok(reply(
            r#"{"access_token":"issued","expires_in":3600,"token_type":"Bearer"}"#,
        ))
    }
}
impl PasswordTransport for Controlled {
    fn send(&self, request: &transport::HttpRequest) -> io::Result<HttpReply> {
        if request.url.contains("/common/userrealm/") {
            return Ok(reply("{}"));
        }
        assert!(request.url.contains("/organizations/"));
        if request.url.contains("openid-configuration") {
            return Ok(discover("organizations"));
        }
        let form = BTreeMap::from_iter(request.form.clone());
        assert_eq!(form["client_id"], "agent");
        assert_eq!(form["username"], "user@example.com");
        assert_eq!(form["password"], "agent-password");
        assert!(
            form["scope"]
                .split_whitespace()
                .any(|scope| scope == "custom/.default")
        );
        assert!(!format!("{request:?}").contains("agent-password"));
        Ok(reply(
            r#"{"access_token":"issued","expires_in":3600,"id_token_claims":{"aud":"agent","iss":"https://login.microsoftonline.com/tenant/v2.0","sub":"subject","tid":"tenant","preferred_username":"user@example.com"},"client_info":"eyJ1aWQiOiJ1aWQiLCJ1dGlkIjoidXRpZCJ9"}"#,
        ))
    }
}

#[tokio::test]
async fn agent_client_secret_grant() {
    let server = state_for(&empty_config());
    let agent = RegisteredA2aAgent {
        agent_card_params:serde_json::from_str(r#"{"url":"https://example.org/agent"}"#).unwrap(),
        litellm_params:serde_json::from_str(r#"{"tenant_id":"tenant","client_id":"client","client_secret":"agent-client-secret","headers":{"Authorization":"Bearer stale","X-Agent":"hello"}}"#).unwrap()
    };
    let resolver = Authorized {
        agent,
        server,
        environment: BTreeMap::new(),
        http: Arc::new(Controlled),
    };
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
    let resolver = Authorized {
        agent: RegisteredA2aAgent {
            agent_card_params: Options::new(),
            litellm_params: serde_json::from_str(params).unwrap(),
        },
        server: state_for(&empty_config()),
        environment: BTreeMap::from([
            ("AZURE_TENANT_ID".to_owned(), "host-tenant".to_owned()),
            ("AZURE_CLIENT_SECRET".to_owned(), "host-secret".to_owned()),
            ("AZURE_TOKEN_CREDENTIALS".to_owned(), "prod".to_owned()),
        ]),
        http: Arc::new(Controlled),
    };
    let token = resolver.token(&resolver.agent.litellm_params).unwrap();
    assert_eq!(token.expose_secret(), "issued");
}
