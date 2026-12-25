use betterlite_logging::logging_state::LoggingState;
use rust_decimal::Decimal;

use super::diagnostics::{self, DiagnosticInput};
use super::{CostRecorder, Parsed, RecordResponse, flow, parse, view};
use crate::cost::context::ProviderInference;
use crate::cost::prepare::ResponseView;

// Ports _record_zero_cost_diagnostic for a cost the success step took from the answer's hidden params.
pub fn record_hidden<Inference>(
    recorder: &CostRecorder<'_, Inference>,
    log: &mut LoggingState,
    response: RecordResponse<'_>,
    cost: Decimal,
) where
    Inference: ProviderInference,
{
    let mut request = flow::ViewRequest {
        cache_hit: None,
        litellm_model_name: None,
        router_model_id: None,
        background: false,
        body: None,
    };
    let parsed = match parse(response, &mut request) {
        Parsed::View(parsed) => parsed,
        Parsed::GenerateContent(body) => view::body_view(body),
    };
    let found = match parsed {
        Ok(found) => found,
        Err(error) => {
            tracing::debug!(%error, "zero_cost_diagnostic skipped");
            return;
        }
    };
    let answer = found.unwrap_or(ResponseView::Other);
    let input = DiagnosticInput {
        view: &answer,
        background: request.background,
        cost: Some(cost),
        calculation_failed: false,
        litellm_model_name: None,
        router_model_id: view::hidden_text(&answer, "model_id").map(str::to_owned),
    };
    diagnostics::record_diagnostic(recorder, log, &input);
}
