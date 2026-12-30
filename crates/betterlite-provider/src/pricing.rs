mod google;
pub mod grounding;
pub mod image;
pub mod rerank;
mod special;
mod tests;

use betterlite_core::cost::call_price::policy::error::PolicyError;
use betterlite_core::cost::call_price::policy::{
    CharacterPriceRequest, ProviderPricePolicy, RerankPriceRequest, TokenPriceRequest, VertexRoute,
};
use betterlite_core::routes::CallType;
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::token_cost::GenericCostResult;

// The provider-side installation point of call pricing: an operation a provider formula overrides is added here, and the rest stay typed as unavailable.
#[derive(Debug, Clone, Copy, Default)]
pub struct ProviderPricing;

impl ProviderPricePolicy for ProviderPricing {
    fn vertex_route(
        &self,
        model: &str,
        call_type: CallType,
        catalog: &ModelCatalog,
    ) -> Result<VertexRoute, PolicyError> {
        google::vertex_route(model, call_type, catalog)
    }

    fn token_cost(
        &self,
        request: &TokenPriceRequest<'_>,
    ) -> Result<GenericCostResult, PolicyError> {
        google::token_cost(request)
    }

    fn character_cost(
        &self,
        request: &CharacterPriceRequest<'_>,
    ) -> Result<GenericCostResult, PolicyError> {
        google::character_cost(request)
    }

    fn rerank_cost(
        &self,
        request: &RerankPriceRequest<'_>,
    ) -> Result<GenericCostResult, PolicyError> {
        rerank::rerank_price(request)
    }
}
