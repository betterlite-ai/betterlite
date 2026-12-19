use betterlite_context::bedrock_model::{get_bedrock_base_model, strip_bedrock_routing_prefix};
use betterlite_models::model_metadata_resolution::names::NameNormalizers;

use crate::mantle_inputs::region::split_region_prefix;

// The bedrock helpers the model-info resolver takes from the crates above it.
#[must_use]
pub fn name_normalizers() -> NameNormalizers {
    NameNormalizers {
        bedrock_base_model: get_bedrock_base_model,
        bedrock_routing_prefix: strip_bedrock_routing_prefix,
        mantle_region_split: split_region_prefix,
    }
}
