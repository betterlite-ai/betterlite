#![cfg(test)]

use super::{
    Authorized, Options, RegisteredA2aAgent, RegistryInput, resolve_agent_config,
    validate_environment,
};
use crate::routes::tests::{empty_config, state_for};
use betterlite_azure::credentials::source::{CallableTokenProvider, ProviderFailure, TokenReply};
use betterlite_foundry::credentials::AZURE_AI_AGENTS_SCOPE;
use secrecy::SecretString;
use std::collections::BTreeMap;
use std::sync::Arc;

struct Controlled;
impl CallableTokenProvider for Controlled {
    fn token(&self) -> Result<TokenReply, ProviderFailure> {
        Ok(TokenReply::Text(SecretString::from("issued".to_owned())))
    }
}

#[tokio::test]
async fn agent_client_secret_grant() {
    let server = state_for(&empty_config());
    let agent = RegisteredA2aAgent {
        agent_card_params:serde_json::from_str(r#"{"url":"https://example.org/agent"}"#).unwrap(),
        litellm_params:serde_json::from_str(r#"{"tenant_id":"tenant","client_id":"client","client_secret":"password","headers":{"Authorization":"Bearer stale","X-Agent":"hello"}}"#).unwrap()
    };
    let resolver = Authorized {
        agent,
        server,
        environment: BTreeMap::new(),
        provider: |tokens| {
            assert_eq!(tokens.scope, AZURE_AI_AGENTS_SCOPE);
            let env = tokens.tokens.environment;
            assert_eq!(env["AZURE_CREDENTIAL"], "ClientSecretCredential");
            assert_eq!(env["AZURE_TENANT_ID"], "tenant");
            assert_eq!(env["AZURE_CLIENT_ID"], "client");
            assert_eq!(env["AZURE_CLIENT_SECRET"], "password");
            Arc::new(Controlled)
        },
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
