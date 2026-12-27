use betterlite_core::cost::recording::{MantleRegionResolver, PortFailure};
use betterlite_models::decisions::Json;
use indexmap::IndexMap;

use super::records::MantleGlobals;
use super::region::resolve_region;

mod tests;

// The recorder resolves a Mantle call's region from its litellm_params, then the proxy's Mantle globals.
pub struct MantleRegions<'globals> {
    pub globals: &'globals MantleGlobals,
}

impl MantleRegionResolver for MantleRegions<'_> {
    fn region(&self, litellm_params: &IndexMap<String, Json>) -> Result<String, PortFailure> {
        resolve_region(
            text(litellm_params.get("aws_region_name")),
            text(litellm_params.get("api_base")),
            self.globals,
        )
        .map_err(PortFailure::from)
    }
}

const fn text(value: Option<&Json>) -> Option<&str> {
    match value {
        Some(Json::Text(text)) => Some(text.as_str()),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => None,
    }
}
