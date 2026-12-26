use betterlite_bedrock::model_name_normalizers::name_normalizers;
use betterlite_core::cost::completion::lookup::NoHfConfig;
use betterlite_models::fireworks_catalog_metadata::Catalog;
use betterlite_models::model_capability_predicates::CapabilityEnvironment;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_metadata_resolution::MetadataEnvironment;
use betterlite_models::model_metadata_resolution::dynamic::NoDynamicMetadata;
use betterlite_models::model_metadata_resolution::hf_config::HfConfigClient;
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_models::resolution::ResolutionContext;

use crate::bedrock_dispatch::transform::Environment;

// The tables B2221's predicates read for one lookup: the cost map, with no live metadata and no HF reads.
pub(super) struct Sources<'call> {
    pub(super) resolution: &'call ResolutionContext<'call>,
    pub(super) cost_map: &'call ModelCostMap,
    pub(super) hf: HfConfigClient<NoHfConfig>,
    pub(super) providers: Catalog,
}

impl Sources<'_> {
    pub(super) fn environment<'env>(
        &'env self,
        keys: &'env mut ModelCostKeys,
    ) -> Environment<'env> {
        CapabilityEnvironment {
            metadata: MetadataEnvironment {
                model_cost: &self.cost_map.entries,
                vertex: &self.cost_map.vertex,
                generalizations: &self.resolution.catalog.generalizations,
                resolution: self.resolution,
                normalizers: name_normalizers(),
            },
            keys,
            dynamic: &NoDynamicMetadata,
            hf: &self.hf,
            provider_catalog: &self.providers,
            provider_generation: 0,
        }
    }
}
