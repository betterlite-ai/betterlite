use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_foundry::chat::sources::NoSources;
use betterlite_foundry::credentials::agent::{
    AgentSecrets, AgentTokenRequest, get_azure_ai_agent_entra_token, resolve_agent_auth_header,
};
use betterlite_foundry::credentials::error::CredentialsError;
use betterlite_prompts::arguments::json::Object;
use betterlite_provider::a2a_chat::auth::{EntraResolver, resolve_a2a_hop_auth_header};
use betterlite_proxy::agent_endpoints::a2a_forwarding::backend_auth::{AgentParams, HopAuth};
use betterlite_proxy::agent_endpoints::a2a_forwarding::headers::HeaderPairs;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::SecretString;
use tokio::runtime::Handle;

use super::error::BackendAuthError;

// resolve_azure_ai_agent_auth_header over a copy of the live environment; like the server's other Azure callers it holds no Azure AD token source
struct AgentEntra<'data> {
    environment: &'data BTreeMap<String, String>,
    secrets: &'data SecretLookup,
}

type Mint<T> = fn(&AgentTokenRequest<'_>, &AgentSecrets) -> Result<T, CredentialsError>;

impl AgentEntra<'_> {
    fn mint_with<T>(&self, params: &Object, mint: Mint<T>) -> Result<T, CredentialsError> {
        let request = AgentTokenRequest {
            params,
            environment: self.environment,
            secrets: self.secrets,
            sources: &NoSources,
        };
        mint(&request, &AgentSecrets::resolve(&request)?)
    }
}

impl EntraResolver for AgentEntra<'_> {
    fn token(&self, params: &Object) -> Result<SecretString, CredentialsError> {
        self.mint_with(params, get_azure_ai_agent_entra_token)
    }

    fn auth_header(&self, params: &Object) -> Result<BTreeMap<String, String>, CredentialsError> {
        self.mint_with(params, resolve_agent_auth_header)
    }
}

#[derive(Clone)]
pub struct EntraHopAuth {
    pub secrets: LiveSecrets,
}

impl HopAuth for EntraHopAuth {
    type Failure = BackendAuthError;

    async fn resolve(
        &self,
        litellm_params: &AgentParams,
        custom_llm_provider: Option<&str>,
    ) -> Result<Option<HeaderPairs>, BackendAuthError> {
        let params = serde_json::from_value::<Object>(serde_json::to_value(litellm_params)?)?;
        let provider = custom_llm_provider.map(str::to_owned);
        let environment = self.secrets.environment.lock().await.clone();
        let lookup = Arc::clone(&self.secrets.lookup);
        // LiteLLM mints the Entra token in asyncio.to_thread, and the secret reads may call a manager, so both run on the blocking pool
        let minted = Handle::current().spawn_blocking(move || {
            let resolver = AgentEntra {
                environment: &environment,
                secrets: &lookup,
            };
            resolve_a2a_hop_auth_header(&params, provider.as_deref(), &resolver)
        });
        let header = minted.await??;
        Ok(header.map(|pairs| pairs.into_iter().collect()))
    }
}
