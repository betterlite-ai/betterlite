use betterlite_foundry::chat::sources::NoSources;
use betterlite_foundry::credentials::agent::{
    AgentSecrets, AgentTokenRequest, resolve_agent_auth_header,
};
use betterlite_prompts::arguments::json::Object;
use betterlite_provider::a2a_chat::auth::a2a_hop_uses_entra;
use betterlite_proxy::agent_endpoints::a2a_forwarding::backend_auth::{AgentParams, HopAuth};
use betterlite_proxy::agent_endpoints::a2a_forwarding::headers::HeaderPairs;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;

use super::error::BackendAuthError;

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
        if !a2a_hop_uses_entra(&params, custom_llm_provider) {
            return Ok(None);
        }
        let environment = self.secrets.environment.lock().await.clone();
        let secrets = self.secrets.lookup.as_ref();
        let resolved = AgentSecrets::resolve(&params, &environment, secrets).await?;
        let request = AgentTokenRequest {
            params: &params,
            environment: &environment,
            secrets,
            sources: &NoSources,
        };
        let header = resolve_agent_auth_header(&request, &resolved)?;
        Ok(Some(header.into_iter().collect()))
    }
}
