use std::sync::Arc;

use betterlite_core::cost::call_price::CustomCostPerToken;
use betterlite_core::cost::prepare::BillingTokenCounter;
use betterlite_core::cost::recording::PortFailure;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::response::ChatResponse;
use betterlite_provider::pricing::grounding::ProviderFormulas;
use betterlite_server_mcp::lens_inference::charge::{CostCalculator, CostError, CustomRates};
use rust_decimal::Decimal;

use super::charge_source::LensReply;
use super::{CostPortError, price};
use crate::cost_service::CostService;
use crate::pass_through_logging::response_costing::{ResponseCostRequest, ResponseCostService};
use crate::passthrough_runtime::rates::usage_from_body;
use crate::state::ServerState;

// The server's cost slot as a response cost service, for a parked stream's failure row outside the pass-through runtime
pub struct SlotCosts {
    pub server: Arc<ServerState>,
    pub counter: Arc<dyn BillingTokenCounter>,
}

impl SlotCosts {
    fn service(&self) -> Result<&CostService<ProviderFormulas>, CostPortError> {
        match &self.server.cost_service.service {
            Ok(service) => Ok(Arc::as_ref(service)),
            Err(error) => Err(CostPortError::Slot {
                reason: error.to_string(),
            }),
        }
    }
}

impl ResponseCostService for SlotCosts {
    fn completion_cost(&self, request: &ResponseCostRequest<'_>) -> Result<Decimal, PortFailure> {
        let service = self.service()?;
        price(service, self.counter.as_ref(), request).map_err(PortFailure::from)
    }
}

// litellm.completion_cost for the Lens analysis reply, with custom_cost_per_token when its one deployment sets both rates
impl CostCalculator for SlotCosts {
    fn completion_cost(
        &self,
        response: &ChatResponse,
        custom: Option<&CustomRates<'_>>,
    ) -> Result<Decimal, CostError> {
        let body = serde_json::to_value(response)
            .and_then(serde_json::from_value::<Json>)
            .map_err(|error| {
                tracing::warn!(%error, "the Lens analysis reply could not be read for pricing");
                CostError::Unavailable
            })?;
        let source = LensReply {
            model: custom.map_or(response.model.as_str(), |rates| rates.model),
            usage: usage_from_body(&body),
            custom: custom.map(|rates| CustomCostPerToken {
                input_cost_per_token: rates.input_cost_per_token,
                output_cost_per_token: rates.output_cost_per_token,
                cache_read_input_token_cost: None,
                cache_creation_cost: None,
            }),
        };
        self.service()
            .and_then(|service| price(service, self.counter.as_ref(), &source))
            .map_err(|error| {
                tracing::warn!(%error, "the Lens analysis reply could not be priced");
                CostError::Unavailable
            })
    }
}

mod tests;
