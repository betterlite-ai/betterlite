use std::sync::Arc;
use std::time::Duration;

use betterlite_azure::azure_certificate::assertion::RandomIds;
use betterlite_azure::azure_certificate::credential::StdFiles;
use betterlite_azure::azure_client_secret::SecretSnapshot;
use betterlite_azure::azure_managed_identity::runtime::FsTokenFiles;
use betterlite_foundry::credentials::agent::{
    AgentSecrets, AgentTokenRequest, resolve_agent_auth_header,
};
use betterlite_prompts::arguments::json::{Json, Object};
use betterlite_provider::a2a_chat::auth::a2a_hop_uses_entra;
use betterlite_proxy::agent_endpoints::a2a_forwarding::backend_auth::{AgentParams, HopAuth};
use betterlite_proxy::agent_endpoints::a2a_forwarding::headers::HeaderPairs;
use secrecy::SecretString;
use tokio::runtime::Handle;
use tokio::time::sleep;

use super::error::BackendAuthError;
use crate::api::ocr_wiring::azure::Sources;
use crate::redis_cloud_auth::azure_http::AzureHttp;
use crate::redis_cloud_auth::azure_runtime::{ProductionClock, ProductionHost, ThreadScheduler};
use crate::state::ServerState;
use crate::state::azure_runtime::{EmbeddingGrants, EmbeddingSources, Sdk};

// bounds the grants' managed identity waits to the A2A setup deadline the route already enforces
const MINT_DEADLINE: Duration = Duration::from_secs(90);

// the hop mints through the Azure runtime the embedding route shares: its grants, its four blocking slots and a test's injected sources
#[derive(Clone)]
pub struct EntraHopAuth {
    pub server: Arc<ServerState>,
}

impl EntraHopAuth {
    async fn sources(&self, params: &Object) -> Result<EmbeddingSources, BackendAuthError> {
        let server = &self.server;
        let init = server.azure_runtime.grants.get_or_try_init(|| async {
            let (client, runtime) = (server.shared.client.clone(), Handle::current());
            let sdk = Sdk {
                host: |environment| Box::new(ProductionHost { environment }),
                files: Arc::new(StdFiles),
                tokens: Arc::new(FsTokenFiles),
                scheduler: Arc::new(ThreadScheduler {
                    runtime: runtime.clone(),
                }),
                ids: Arc::new(RandomIds),
            };
            let http = Arc::new(AzureHttp { runtime, client });
            EmbeddingGrants::new(server, http, Arc::new(ProductionClock), sdk).map(Arc::new)
        });
        let grants = Arc::clone(init.await?);
        let mut live = Sources {
            server: Arc::clone(server),
            environment: server.shared.live_secrets.environment.lock().await.clone(),
            values: SecretSnapshot::default(),
        };
        // the OIDC exchange reads the federated assertion from this snapshot inside the blocking mint
        if server.azure_runtime.sources.is_none()
            && let Some(Json::Text(token)) = params.get("azure_ad_token")
        {
            let assertion = SecretString::from(token.clone());
            live.values = SecretSnapshot::prepare(&live, None, Some(&assertion)).await;
        }
        let end = sleep(MINT_DEADLINE).deadline();
        Ok(EmbeddingSources { live, grants, end })
    }
}

impl HopAuth for EntraHopAuth {
    type Failure = BackendAuthError;

    async fn resolve(
        &self,
        litellm_params: &AgentParams,
        custom_llm_provider: Option<&str>,
    ) -> Result<Option<HeaderPairs>, BackendAuthError> {
        let params = serde_json::from_value::<Object>(serde_json::to_value(litellm_params)?)?;
        // an agent whose hop takes no Entra token never waits for the Azure grants or a blocking slot
        if !a2a_hop_uses_entra(&params, custom_llm_provider) {
            return Ok(None);
        }
        let sources = self.sources(&params).await?;
        let lookup = &self.server.shared.live_secrets.lookup;
        let resolved = AgentSecrets::resolve(&params, &sources.live.environment, lookup).await?;
        let capacity = Arc::clone(&self.server.azure_runtime.capacity);
        let permit = capacity.acquire_owned().await?;
        // LiteLLM mints the Entra token in asyncio.to_thread, and the grants block
        let minted = self.server.shared.http.tracker.spawn_blocking(move || {
            let _permit = permit;
            let state = &sources.live.server;
            let injected = state.azure_runtime.sources.as_deref();
            let request = AgentTokenRequest {
                params: &params,
                environment: &sources.live.environment,
                secrets: &state.shared.live_secrets.lookup,
                sources: injected.unwrap_or(&sources),
            };
            resolve_agent_auth_header(&request, &resolved)
        });
        let header = minted.await??;
        Ok(Some(header.into_iter().collect()))
    }
}
