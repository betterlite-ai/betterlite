use betterlite_server_management::model_ptu_pricing as shared;

// LiteLLM's _PTU_PRICED_PAIR: the two fields that make a deployment bill reserved capacity
pub const PTU_PRICED_PAIR: [&str; 2] = shared::PTU_PRICED_PAIR;

// both blobs of a deployment as LiteLLM dumps them with exclude_none, so a null reads as absent
pub type DeploymentBlobs<'blob> = shared::DeploymentBlobs<'blob>;

pub mod catalog {
    use betterlite_db::stored_cipher::DbCipher;
    use betterlite_models::model_catalog_keys::ModelCostKeys;
    use betterlite_models::model_registration::JsonObject;
    use betterlite_router::deployment_model_info::metadata::ModelMetadataSource;
    use betterlite_server_management::model_ptu_pricing::catalog as shared;

    // a text base_model wins over the stored model, and a lookup that fails or finds nothing is an empty entry
    #[must_use]
    pub async fn cost_map_entry<Source>(
        source: &Source,
        keys: &mut ModelCostKeys,
        cipher: &DbCipher,
        stored_params: &JsonObject,
        incoming_model_info: &JsonObject,
    ) -> JsonObject
    where
        Source: ModelMetadataSource,
    {
        shared::cost_map_entry(source, keys, cipher, stored_params, incoming_model_info).await
    }

    #[must_use]
    pub fn loaded_catalog_entry(
        incoming_model_info: &JsonObject,
        catalog: &dyn shared::LoadedCatalog,
    ) -> JsonObject {
        shared::loaded_catalog_entry(incoming_model_info, catalog)
    }
}

pub mod delta {
    use betterlite_models::model_registration::JsonObject;
    use betterlite_server_management::jobs::ptu::attribution::PtuAttribution;
    use betterlite_server_management::model_ptu_pricing::delta as shared;

    use super::DeploymentBlobs;
    use super::error::PtuPricingError;

    pub type PtuPatch<'patch> = shared::PtuPatch<'patch>;
    pub type PtuPricingDelta = shared::PtuPricingDelta;

    // a patch that takes a deployment off PTU drops the zeros PTU wrote, or the deployment would serve for free
    pub async fn ptu_pricing_delta(
        stored_model_info: &JsonObject,
        blobs: DeploymentBlobs<'_>,
        patch: PtuPatch<'_>,
        attribution: &dyn PtuAttribution,
    ) -> Result<PtuPricingDelta, PtuPricingError> {
        shared::ptu_pricing_delta(stored_model_info, blobs, patch, attribution).await
    }
}

pub mod error {
    use betterlite_server_management::model_ptu_pricing::error as shared;

    pub type PtuPricingError = shared::PtuPricingError;
}

pub mod prices {
    use betterlite_models::decisions::Json;
    use betterlite_server_management::model_ptu_pricing::prices as shared;

    #[must_use]
    pub fn is_nonzero_rate(value: &Json) -> bool {
        shared::is_nonzero_rate(value)
    }

    // an all-zero table is how a rate is expressed as free
    #[must_use]
    pub fn is_nonzero_price(value: &Json) -> bool {
        shared::is_nonzero_price(value)
    }

    #[must_use]
    pub fn is_zero_price(value: &Json) -> bool {
        shared::is_zero_price(value)
    }
}

pub mod zeroed {
    use betterlite_models::model_registration::JsonObject;
    use betterlite_models::ptu_pricing::zeroed::PtuZeroedPricing;
    use betterlite_server_management::jobs::ptu::attribution::PtuAttribution;
    use betterlite_server_management::model_ptu_pricing::zeroed as shared;

    use super::DeploymentBlobs;
    use super::error::PtuPricingError;

    // only a price the caller supplies is refused; one already stored is zeroed on the next save instead
    pub async fn check_ptu_unpriced(
        model_info: &JsonObject,
        supplied: &JsonObject,
        attribution: &dyn PtuAttribution,
    ) -> Result<(), PtuPricingError> {
        shared::check_ptu_unpriced(model_info, supplied, attribution).await
    }

    // empty unless the deployment bills reserved capacity, since per-token rates would charge the same traffic twice
    pub async fn ptu_zeroed_pricing(
        blobs: DeploymentBlobs<'_>,
        supplied: &JsonObject,
        attribution: &dyn PtuAttribution,
    ) -> Result<PtuZeroedPricing, PtuPricingError> {
        shared::ptu_zeroed_pricing(blobs, supplied, attribution).await
    }

    pub fn write_ptu_pricing(
        pricing: &PtuZeroedPricing,
        blob: &mut JsonObject,
    ) -> Result<(), PtuPricingError> {
        shared::write_ptu_pricing(pricing, blob)
    }

    // the deployment add_new_model stores: its own litellm_params are both the supplied and the stored prices
    pub async fn ptu_priced_deployment(
        litellm_params: &mut JsonObject,
        model_info: &mut JsonObject,
        attribution: &dyn PtuAttribution,
    ) -> Result<(), PtuPricingError> {
        shared::ptu_priced_deployment(litellm_params, model_info, attribution).await
    }
}

#[cfg(any(test, feature = "testing"))]
pub mod testing {
    use betterlite_server_management::model_ptu_pricing::testing as shared;

    pub type CostMap = shared::CostMap;
    pub type Unreachable = shared::Unreachable;
}

mod tests;
