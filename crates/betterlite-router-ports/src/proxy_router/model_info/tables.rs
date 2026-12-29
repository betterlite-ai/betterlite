use std::collections::BTreeSet;

use betterlite_bedrock::model_name_normalizers::name_normalizers;
use betterlite_models::entry::ModelFields;
use betterlite_models::fireworks_catalog_metadata::{
    Catalog as FireworksCatalog, MODEL_COST_KEY_PREFIX,
};
use betterlite_models::identity::declared::authenticating_provider;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_metadata_resolution::names::{
    ModelCostMap, PotentialNamesInput, apply_aliases, potential_model_names,
};
use betterlite_models::model_registration::{JsonObject, ModelInfoLookup as _};
use betterlite_models::resolution::ResolutionContext;
use indexmap::IndexMap;
use serde_json::value::{RawValue, to_raw_value};

use super::RouterModelInfo;
use crate::proxy_router::router::ProxyRouter;

// The live cost entries whose keys the static lookup of one request can match.
pub(super) fn static_cost_entries(
    model: &str,
    custom_llm_provider: Option<&str>,
    resolution: &ResolutionContext<'_>,
    cost_map: &ModelCostMap,
    model_cost: &JsonObject,
) -> IndexMap<String, Box<RawValue>> {
    let mut aliased_model = model.to_owned();
    let mut provider = custom_llm_provider.map(str::to_owned);
    apply_aliases(&mut aliased_model, &mut provider, &cost_map.vertex);
    let declared = provider
        .as_deref()
        .or_else(|| authenticating_provider(Some(&aliased_model), None).map(<&'static str>::from));
    let names = potential_model_names(&PotentialNamesInput {
        model: &aliased_model,
        custom_llm_provider: declared,
        resolution,
        normalizers: name_normalizers(),
    });
    let candidates = [
        aliased_model.as_str(),
        names.combined_model_name.as_str(),
        names.split_model.as_str(),
        names.combined_stripped_model_name.as_str(),
        names.stripped_model_name.as_str(),
        names.provider_prefixed_model_name.as_str(),
    ];
    let wanted: BTreeSet<String> = candidates.into_iter().map(str::to_lowercase).collect();
    model_cost
        .iter()
        .filter(|(key, _value)| wanted.contains(&key.to_lowercase()))
        .filter_map(|(key, value)| Some((key.as_str().to_owned(), to_raw_value(value).ok()?)))
        .collect()
}

// The metadata lookup a live deployment registration runs before ModelRegistry seeds its cost entries.
pub async fn live_registration_info(
    router: &ProxyRouter,
    model: &str,
    model_cost: &JsonObject,
    keys: &mut ModelCostKeys,
) -> Option<JsonObject> {
    let cost_snapshot = router.lookup.model_cost.load();
    let resolution = router.lookup.resolution(&cost_snapshot);
    let snapshot = router.live_snapshot();
    let cost_map = router.cost_map_snapshot();
    let lookup = RouterModelInfo {
        cost_map: &cost_map,
        resolution: &resolution,
        hf: &router.hf,
        snapshot: &snapshot,
        metadata: &router.metadata,
    };
    lookup.get_model_info(model, model_cost, keys).await
}

// B175's provider overlays read a catalog only for fireworks_ai, and only its prefixed keys and this model
#[must_use]
pub fn fireworks_catalog(
    cost_map: &ModelCostMap,
    custom_llm_provider: Option<&str>,
    model: &str,
) -> FireworksCatalog {
    let mut catalog = FireworksCatalog::new();
    if custom_llm_provider != Some("fireworks_ai") {
        return catalog;
    }
    for (key, raw) in &cost_map.entries {
        if !key.starts_with(MODEL_COST_KEY_PREFIX) && key.as_str() != model {
            continue;
        }
        let Ok(fields) = serde_json::from_str::<ModelFields>(raw.get()) else {
            continue;
        };
        catalog.insert(key.clone(), fields);
    }
    catalog
}
