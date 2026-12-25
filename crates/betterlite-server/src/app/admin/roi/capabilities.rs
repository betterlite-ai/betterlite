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
use crate::utility_routes::metadata::MetadataState;

// supports_none_reasoning_effort as the estimator asks it, over the tables the model info route reads, loaded once at mount
pub(super) struct ServerCapabilities {
    pub(super) metadata: MetadataState,
    pub(super) credentials: SelfHostedCredentials,
    pub(super) client: ProxiedClient,
}

#[async_trait]
impl CapabilityLookup for ServerCapabilities {
    async fn supports(&self, model: &str, provider: Option<&str>, key: &str) -> bool {
        let resolution = self.metadata.resolution();
        let dynamic = SelfHostedMetadata {
            client: &self.client,
            credentials: &self.credentials,
            known: &self.metadata.cost_map.entries,
        };
        let hf = HfConfigClient {
            client: NoHfConfig,
            base_url: HF_CONFIG_BASE_URL.to_owned(),
        };
        let provider_catalog = fireworks_catalog(&self.metadata.cost_map, provider, model);
        let mut keys = ModelCostKeys::default();
        let mut environment = CapabilityEnvironment {
            metadata: self.metadata.environment(&resolution),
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
