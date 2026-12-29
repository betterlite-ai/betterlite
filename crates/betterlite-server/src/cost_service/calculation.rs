use std::time::SystemTime;

use betterlite_core::cost::prepare::BillingTokenCounter;
use betterlite_core::cost::recording::answer_parts::AnswerParts;
use betterlite_core::cost::recording::breakdown::{CalculatedCost, Capture};
use betterlite_core::cost::recording::{CostCalculation, CostRequest, PortFailure};
use betterlite_provider::pricing::grounding::ProviderFormulas;

use super::response;
use super::view::ChargeView;
use super::{Call, CostService};

mod tests;

pub struct ServiceCost<'call> {
    pub service: &'call CostService<ProviderFormulas>,
    pub counter: &'call dyn BillingTokenCounter,
}

#[async_trait::async_trait]
impl CostCalculation for ServiceCost<'_> {
    async fn calculate(&self, request: &CostRequest<'_>) -> Result<CalculatedCost, PortFailure> {
        self.calculate_with_view(request, self.service.charge_view())
            .await
    }
}

impl ServiceCost<'_> {
    pub(super) async fn calculate_with_view(
        &self,
        request: &CostRequest<'_>,
        view: ChargeView<'_>,
    ) -> Result<CalculatedCost, PortFailure> {
        let parts = AnswerParts::read(request)?;
        let args = parts.completion_args(request);
        let call = Call {
            args: &args,
            counter: self.counter,
        };
        let mut clock = SystemTime::now;
        let mut captured = Capture::default();
        let amount = response::response_cost_with_view(
            (self.service, view),
            &call,
            request.cache_hit,
            &mut clock,
            Some(&mut captured),
        )
        .await?;
        Ok(CalculatedCost {
            amount,
            breakdown: captured.breakdown,
        })
    }
}
