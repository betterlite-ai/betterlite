use std::time::SystemTime;

use betterlite_core::cost::recording::answer_parts::AnswerParts;
use betterlite_core::cost::recording::breakdown::{CalculatedCost, Capture};
use betterlite_core::cost::recording::{CostCalculation, CostRequest, PortFailure};

use crate::cost::engine::Engine;

// The recorder's calculator over the package's engine: B10452's answer parts, then completion_cost.
#[async_trait::async_trait]
impl CostCalculation for Engine {
    async fn calculate(&self, request: &CostRequest<'_>) -> Result<CalculatedCost, PortFailure> {
        let parts = AnswerParts::read(request)?;
        let args = parts.completion_args(request);
        let mut clock = SystemTime::now;
        let mut captured = Capture::default();
        let amount = self.charge(&args, &mut clock, Some(&mut captured)).await?;
        Ok(CalculatedCost {
            amount,
            breakdown: captured.breakdown,
        })
    }
}
