use std::sync::PoisonError;

use betterlite_bedrock::model_name_normalizers::name_normalizers;
use betterlite_core::cost::completion::lookup::NoHfConfig;
use betterlite_models::full_model_metadata::cache::MetadataCaches;
use betterlite_models::full_model_metadata::{FullMetadataSources, HelperSources, get_model_info};
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_metadata_resolution::dynamic::DynamicMetadataSource;
use betterlite_models::model_metadata_resolution::hf_config::HfConfigClient;
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_models::model_metadata_resolution::{MetadataEnvironment, MetadataRequest};
use betterlite_models::model_registration::JsonObject;
use betterlite_models::provider_metadata_factory::selection::MetadataQuery;
use betterlite_models::resolution::ResolutionContext;
use betterlite_openai::openai_base_config::CatalogCapabilities;
use indexmap::IndexMap;
use serde_json::value::RawValue;

use super::parameters::RouterParameters;
use super::tables::fireworks_catalog;

// The tables one full record borrows: the cost map, the static entries its lookup reads, the resolver and the Hugging Face port.
pub struct RecordTables<'call, 'resolution> {
    pub openai: Option<&'call CatalogCapabilities>,
    pub cost_map: &'call ModelCostMap,
    pub model_cost: &'call IndexMap<String, Box<RawValue>>,
    pub resolution: &'call ResolutionContext<'resolution>,
    pub hf: &'call HfConfigClient<NoHfConfig>,
}

// B2225's get_model_info: the parameters, the helper metadata and the provider overlay as one record; callers get a copy, never the cached record.
pub async fn full_model_info<Source>(
    tables: &RecordTables<'_, '_>,
    dynamic: &Source,
    request: &MetadataRequest<'_>,
    keys: &mut ModelCostKeys,
    caches: &MetadataCaches,
) -> Option<JsonObject>
where
    Source: DynamicMetadataSource,
{
    let environment = MetadataEnvironment {
        model_cost: tables.model_cost,
        vertex: &tables.cost_map.vertex,
        generalizations: &tables.resolution.catalog.generalizations,
        resolution: tables.resolution,
        normalizers: name_normalizers(),
    };
    let helper = HelperSources {
        environment: &environment,
        dynamic,
        hf: tables.hf,
    };
    let fireworks = fireworks_catalog(tables.cost_map, request.custom_llm_provider, request.model);
    let parameters = RouterParameters {
        openai: tables.openai,
        resolution: tables.resolution,
        cost_map: tables.cost_map,
    };
    let sources = FullMetadataSources {
        helper,
        provider_query: MetadataQuery {
            catalog: &fireworks,
            generation: keys.generation,
        },
        parameters: &parameters,
    };
    let handle = get_model_info(request, &sources, keys, caches).await.ok()?;
    let record = handle.lock().unwrap_or_else(PoisonError::into_inner);
    Some(record.fields.clone())
}
