use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_core::agents::json::AgentJson;
use betterlite_http::proxy::ProxiedClient;
use betterlite_proxy::agent_endpoints::a2a_forwarding::backend_auth::{AgentParams, AppAuth};
use betterlite_proxy::agent_endpoints::a2a_forwarding::headers::HeaderPairs;
use betterlite_proxy::agent_endpoints::databricks_oauth::config::AgentLitellmParams;
use betterlite_proxy::agent_endpoints::databricks_oauth::header::resolve_oauth_header;
use betterlite_proxy::agent_endpoints::databricks_oauth::token_cache::DatabricksAppOAuthTokenCache;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::ExposeSecret as _;

use super::error::BackendAuthError;
use crate::routing::routing_value_store::wall_clock;

const OAUTH_BLOCK: &str = "databricks_oauth";
const ENVIRONMENT_PREFIX: &str = "os.environ/";
// the fields parse_databricks_oauth_config passes to _resolve_secret
const OAUTH_FIELDS: [&str; 4] = ["client_id", "client_secret", "workspace_url", "scope"];
const AUTHORIZATION: &str = "Authorization";

// LiteLLM keeps one databricks_app_oauth_token_cache per process, so the route state builds this once and every A2A call shares its tokens
#[derive(Clone)]
pub struct DatabricksAppAuth {
    cache: Arc<DatabricksAppOAuthTokenCache>,
    secrets: LiveSecrets,
}

impl DatabricksAppAuth {
    pub fn new(http: ProxiedClient, secrets: LiveSecrets) -> Result<Self, BackendAuthError> {
        let cache = DatabricksAppOAuthTokenCache::new(http, wall_clock())?;
        Ok(Self {
            cache: Arc::new(cache),
            secrets,
        })
    }

    // B4782 reads os.environ/ names through a sync lookup, so get_secret_str runs here first, off the runtime thread and with its errors kept
    async fn referenced_secrets(
        &self,
        litellm_params: &AgentParams,
    ) -> Result<BTreeMap<String, String>, BackendAuthError> {
        let mut resolved = BTreeMap::new();
        let Some(AgentJson::Object(block)) = litellm_params.get(OAUTH_BLOCK) else {
            return Ok(resolved);
        };
        for field in OAUTH_FIELDS {
            let Some(reference) = block.get(field).and_then(AgentJson::as_str) else {
                continue;
            };
            let Some(name) = reference.strip_prefix(ENVIRONMENT_PREFIX) else {
                continue;
            };
            if let Some(secret) = self.secrets.secret_str(reference).await? {
                resolved.insert(name.to_owned(), secret.expose_secret().to_owned());
            }
        }
        Ok(resolved)
    }
}

impl AppAuth for DatabricksAppAuth {
    type Failure = BackendAuthError;

    async fn resolve(
        &self,
        litellm_params: &AgentParams,
    ) -> Result<Option<HeaderPairs>, BackendAuthError> {
        let params =
            serde_json::from_value::<AgentLitellmParams>(serde_json::to_value(litellm_params)?)?;
        let environment = self.referenced_secrets(litellm_params).await?;
        let header = resolve_oauth_header(&self.cache, &params, &environment).await?;
        Ok(header.map(|value| vec![(AUTHORIZATION.to_owned(), value.expose_secret().to_owned())]))
    }
}
