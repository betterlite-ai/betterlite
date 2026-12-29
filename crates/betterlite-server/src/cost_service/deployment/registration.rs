use std::sync::Arc;

use betterlite_core::api::media_relay_logging::spend::decimal_json;
use betterlite_core::cost::recording::PortFailure;
use betterlite_models::catalog::{ModelCatalog, UnknownFields};
use betterlite_models::catalog_generalizations::CatalogGeneralizations;
use betterlite_models::decisions::Json;
use betterlite_models::model_metadata_resolution::names::{ModelCostMap, VertexModelSets};
use betterlite_models::model_registration::{JsonObject, merge::update_dictionary};
use betterlite_models::source::{CatalogSnapshot, CatalogStore};
use betterlite_models::tiered_pricing::{Scalar, TieredPricingError, coerce_cost_per_token};
use indexmap::IndexMap;
use serde_json::value::to_raw_value;

// Nested prices bypass update_dictionary's scalar conversion. Preserve exact YAML decimals.
fn normalize_rates(fields: &mut JsonObject) -> Result<(), TieredPricingError> {
    for (field, rate) in fields {
        if field.contains("cost")
            && let Json::Text(text) = rate
        {
            let value = Scalar::Text(text.clone());
            *rate = decimal_json(coerce_cost_per_token(Some(&value))?);
        }
    }
    Ok(())
}

fn project(key: &str, mut entry: JsonObject) -> Result<ModelCatalog, PortFailure> {
    if let Some(Json::List(tiers)) = entry.get_mut("tiered_pricing") {
        for tier in tiers {
            if let Json::Object(fields) = tier {
                normalize_rates(fields)?;
            }
        }
    }
    if let Some(Json::Object(schedule)) = entry.get_mut("off_peak_pricing") {
        normalize_rates(schedule)?;
        if let Some(Json::List(windows)) = schedule.get_mut("windows") {
            windows.retain(
                |window| matches!(window, Json::Object(rule) if !matches!(rule.get("hours_utc"), None | Some(Json::Null))),
            );
        }
    }
    let bytes = serde_json::to_vec(&IndexMap::from([(key, entry)]))?;
    Ok(ModelCatalog::parse(&bytes, UnknownFields::Warn)?)
}

// A registration applies after adoption. Validate only its row, then overlay the pinned tables privately.
pub(super) fn registered_store(
    snapshot: &CatalogSnapshot,
    key: String,
    rates: &JsonObject,
) -> Result<Arc<CatalogStore>, PortFailure> {
    let mut entries = snapshot.cost_map.entries.clone();
    let mut entry = serde_json::from_str(entries.get(&key).map_or("{}", |row| row.get()))?;
    update_dictionary(&mut entry, rates);
    let raw = to_raw_value(&entry)?;
    let mut registered = project(&key, entry)?;
    entries.insert(key, raw);
    let public = &snapshot.catalog;
    let mut catalog = ModelCatalog {
        entries: public.entries.clone(),
        lookup: public.lookup.clone(),
        generalizations: CatalogGeneralizations::install(public.generalizations.rules.clone()).0,
        warnings: registered.warnings,
        revision: None,
        adopted_size: entries.len(),
    };
    catalog.entries.append(&mut registered.entries);
    catalog.lookup.append(&mut registered.lookup);
    let overlay = CatalogSnapshot {
        catalog: Arc::new(catalog),
        cost_map: Arc::new(ModelCostMap {
            vertex: VertexModelSets::build(&entries),
            entries,
        }),
        provenance: snapshot.provenance.clone(),
    };
    Ok(Arc::new(CatalogStore::from(Arc::new(overlay))))
}
