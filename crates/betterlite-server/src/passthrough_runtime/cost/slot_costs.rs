use std::sync::Arc;

use betterlite_core::cost::prepare::BillingTokenCounter;
use betterlite_core::cost::recording::PortFailure;
use rust_decimal::Decimal;

use super::{CostPortError, price};
use crate::pass_through_logging::response_costing::{ResponseCostRequest, ResponseCostService};
use crate::state::ServerState;

// The server's cost slot as a response cost service, for a parked stream's failure row outside the pass-through runtime
pub struct SlotCosts {
    pub server: Arc<ServerState>,
    pub counter: Arc<dyn BillingTokenCounter>,
}

impl ResponseCostService for SlotCosts {
    fn completion_cost(&self, request: &ResponseCostRequest<'_>) -> Result<Decimal, PortFailure> {
        let service =
            self.server
                .cost_service
                .service
                .as_ref()
                .map_err(|error| CostPortError::Slot {
                    reason: error.to_string(),
                })?;
        price(service, self.counter.as_ref(), request).map_err(PortFailure::from)
    }
}

mod tests;
