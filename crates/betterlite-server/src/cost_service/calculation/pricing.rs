use betterlite_core::cost::call_price::policy::error::PolicyError;
use betterlite_core::cost::call_price::policy::{
    CharacterPriceRequest, ProviderPricePolicy, RerankPriceRequest, TokenPriceRequest, VertexRoute,
};
use betterlite_core::routes::CallType;
use betterlite_models::token_cost::GenericCostResult;
use betterlite_provider::pricing::ProviderPricing;

// The installed native policy: ProviderPricing's formulas plus LiteLLM's rerank cost.
pub(crate) struct NativePricing;

impl ProviderPricePolicy for NativePricing {
    fn vertex_route(&self, model: &str, call_type: CallType) -> Result<VertexRoute, PolicyError> {
        ProviderPricing.vertex_route(model, call_type)
    }

    fn token_cost(
        &self,
        request: &TokenPriceRequest<'_>,
    ) -> Result<GenericCostResult, PolicyError> {
        ProviderPricing.token_cost(request)
    }

    fn character_cost(
        &self,
        request: &CharacterPriceRequest<'_>,
    ) -> Result<GenericCostResult, PolicyError> {
        ProviderPricing.character_cost(request)
    }

    fn rerank_cost(
        &self,
        request: &RerankPriceRequest<'_>,
    ) -> Result<GenericCostResult, PolicyError> {
        ProviderPricing.rerank_cost(request)
    }
}
