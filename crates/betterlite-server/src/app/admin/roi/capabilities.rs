use std::sync::{Arc, Weak};

use async_trait::async_trait;
use betterlite_core::cost::completion::lookup::NoHfConfig;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::self_hosted_metadata::{SelfHostedCredentials, SelfHostedMetadata};
use betterlite_models::model_capability_predicates::{
    CapabilityEnvironment, CapabilityPredicates as _, CapabilityRequest,
};
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_metadata_resolution::hf_config::{HF_CONFIG_BASE_URL, HfConfigClient};
use betterlite_router_ports::proxy_router::model_info::tables::fireworks_catalog;

use crate::roi_sync::capabilities::CapabilityLookup;
use crate::state::ServerState;
use crate::utility_routes::metadata::MetadataState;

// supports_none_reasoning_effort as the estimator asks it; the state is weak so the SyncManager in Shared holds no cycle
pub(super) struct ServerCapabilities {
    pub(super) state: Weak<ServerState>,
    pub(super) credentials: SelfHostedCredentials,
    pub(super) client: ProxiedClient,
}

impl ServerCapabilities {
    // litellm.model_cost at the call, as the model info route reads it: the installed router's map, or the bundled one before a router
    fn metadata(&self) -> Option<MetadataState> {
        let state = self.state.upgrade()?;
        let built = MetadataState::build(
            &state.config,
            Arc::clone(&state.executor.bundled_catalog),
            state.shared.router.get().as_deref(),
        );
        match built {
            Ok(metadata) => Some(metadata),
            Err(error) => {
                tracing::warn!(%error, "the ROI estimator could not load the capability tables");
                None
            }
        }
    }

    async fn supports_over(
        &self,
        metadata: &MetadataState,
        model: &str,
        provider: Option<&str>,
        key: &str,
    ) -> bool {
        let resolution = metadata.resolution();
        let dynamic = SelfHostedMetadata {
            client: &self.client,
            credentials: &self.credentials,
            known: &metadata.cost_map.entries,
        };
        let hf = HfConfigClient {
            client: NoHfConfig,
            base_url: HF_CONFIG_BASE_URL.to_owned(),
        };
        let provider_catalog = fireworks_catalog(&metadata.cost_map, provider, model);
        let mut keys = ModelCostKeys::default();
        let mut environment = CapabilityEnvironment {
            metadata: metadata.environment(&resolution),
            keys: &mut keys,
            dynamic: &dynamic,
            hf: &hf,
            provider_catalog: &provider_catalog,
            provider_generation: 0_u64,
        };
        let request = CapabilityRequest {
            model,
            custom_llm_provider: provider,
        };
        environment.supports_factory(&request, key).await
    }
}

#[async_trait]
impl CapabilityLookup for ServerCapabilities {
    // _supports_factory answers False when the lookup raises, so a stopped server or tables that did not load answer false
    async fn supports(&self, model: &str, provider: Option<&str>, key: &str) -> bool {
        let Some(metadata) = self.metadata() else {
            return false;
        };
        self.supports_over(&metadata, model, provider, key).await
    }
}
