use std::sync::Arc;

use betterlite_core::cost::recording::RecordInput;
use betterlite_logging::logging_state::LoggingState;
use betterlite_server_passthrough::pass_through_logging::vertex_ai_live_logging::{
    LiveCostRecorder, VertexAiLiveLogger,
};
use rust_decimal::Decimal;

use super::RuntimeInputs;
use crate::stream_usage_cost::StreamCostRecorder;

// B1717's recorder behind the sync port B3643's session pricing calls once per turn.
pub(super) struct RuntimeLiveCost(Arc<dyn StreamCostRecorder>);

impl LiveCostRecorder for RuntimeLiveCost {
    fn response_cost(&self, log: &mut LoggingState, input: RecordInput<'_>) -> Option<Decimal> {
        self.0.response_cost(log, input)
    }
}

impl From<&RuntimeInputs> for VertexAiLiveLogger {
    fn from(inputs: &RuntimeInputs) -> Self {
        let recorder = Arc::new(RuntimeLiveCost(Arc::clone(&inputs.stream_recorder)));
        Self::new(recorder)
    }
}
