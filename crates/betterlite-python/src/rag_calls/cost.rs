use super::error::BuildFailure;
use crate::cost::settings::{Settings, SettingsWire};
use betterlite_core::cost::completion::lookup::CatalogLookup;
// the wheel's price map, read by vector_store_search_cost and rerank_cost
#[cfg_attr(test, mutants::skip)]
pub(crate) fn price_lookup(text: &str) -> Result<CatalogLookup, BuildFailure> {
    let wire: SettingsWire = serde_json::from_str(text).map_err(BuildFailure::Json)?;
    let settings = Settings::build(wire).map_err(BuildFailure::Settings)?;
    Ok(settings.lookup)
}
