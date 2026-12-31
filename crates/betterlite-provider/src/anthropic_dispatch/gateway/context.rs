use betterlite_anthropic::anthropic_capability_catalog::CatalogSources;
use betterlite_bedrock::mantle_inputs::region::split_region_prefix;
use betterlite_context::anthropic_catalog_lookup::RawCatalog;
use betterlite_context::bedrock_model::{get_bedrock_base_model, strip_bedrock_routing_prefix};
use betterlite_core::cost::completion::lookup::NoHfConfig;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::model_capability_predicates::CapabilityEnvironment;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_metadata_resolution::MetadataEnvironment;
use betterlite_models::model_metadata_resolution::dynamic::NoDynamicMetadata;
use betterlite_models::model_metadata_resolution::names::NameNormalizers;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::resolution::ResolutionContext;
use betterlite_models::source::CatalogSnapshot;
use std::sync::Arc;

use crate::anthropic_dispatch::gateway::runtime::{AnthropicRuntime, raw_catalog};

pub(super) struct Catalogs<'call> {
    pub(super) runtime: &'call AnthropicRuntime,
    snapshot: Arc<CatalogSnapshot>,
    source: Arc<RawCatalog>,
}

pub(super) fn catalogs(runtime: &AnthropicRuntime) -> Catalogs<'_> {
    let snapshot = runtime.model_cost.load();
    let source = raw_catalog(&runtime.raw, &snapshot);
    Catalogs {
        runtime,
        snapshot,
        source,
    }
}

impl Catalogs<'_> {
    pub(super) fn sources(&self) -> CatalogSources<'_> {
        CatalogSources {
            patterns: &self.runtime.patterns,
            runtime: &self.source,
            packaged: &self.source,
        }
    }

    pub(super) fn capability_environment<'call>(
        &'call self,
        resolution: &'call ResolutionContext<'call>,
        keys: &'call mut ModelCostKeys,
    ) -> CapabilityEnvironment<'call, NoDynamicMetadata, NoHfConfig> {
        CapabilityEnvironment {
            metadata: self.metadata(resolution),
            keys,
            dynamic: &NoDynamicMetadata,
            hf: &self.runtime.hf,
            provider_catalog: &self.runtime.provider_catalog,
            provider_generation: 0,
        }
    }

    pub(super) fn resolution(&self) -> ResolutionContext<'_> {
        let runtime = self.runtime;
        ResolutionContext {
            catalog: &self.snapshot.catalog,
            known_model_names: &runtime.known_model_names,
            custom_providers: &runtime.custom_providers,
            environment: &runtime.environment,
            registry: JSONProviderRegistry::load(),
            policies: ProviderPolicies::default(),
            globals: runtime.credentials.clone(),
        }
    }

    fn metadata<'call>(
        &'call self,
        resolution: &'call ResolutionContext<'call>,
    ) -> MetadataEnvironment<'call> {
        MetadataEnvironment {
            model_cost: &self.snapshot.cost_map.entries,
            vertex: &self.snapshot.cost_map.vertex,
            generalizations: &self.snapshot.catalog.generalizations,
            resolution,
            normalizers: NameNormalizers {
                bedrock_base_model: get_bedrock_base_model,
                bedrock_routing_prefix: strip_bedrock_routing_prefix,
                mantle_region_split: split_region_prefix,
            },
        }
    }
}
