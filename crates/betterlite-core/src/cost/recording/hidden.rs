use betterlite_logging::logging_state::LoggingState;
use rust_decimal::Decimal;

use super::diagnostics::{self, DiagnosticInput};
use super::view::JsonResponseError;
use super::{CostRecorder, Parsed, RecordResponse, flow, parse, view};
use crate::cost::completion::usage::logging_usage;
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
    let parsed = parse(response, &mut request);
    let background = request.background;
    match parsed {
        Parsed::View(found) => diagnose(recorder, log, found, background, cost),
        Parsed::GenerateContent(body) => {
            diagnose(recorder, log, view::body_view(body), background, cost);
        }
        Parsed::Realtime(record) => match logging_usage(&record.usage) {
            Ok(usage) => {
                let session = ResponseView::Realtime {
                    record,
                    usage: &usage,
                };
                diagnose(recorder, log, Ok(Some(session)), background, cost);
            }
            Err(error) => {
                let failed = Err(JsonResponseError::RealtimeUsage(Box::new(error)));
                diagnose(recorder, log, failed, background, cost);
            }
        },
    }
}

fn diagnose<Inference>(
    recorder: &CostRecorder<'_, Inference>,
    log: &mut LoggingState,
    parsed: Result<Option<ResponseView<'_>>, JsonResponseError>,
    background: bool,
    cost: Decimal,
) where
    Inference: ProviderInference,
{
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
        background,
        cost: Some(cost),
        calculation_failed: false,
        litellm_model_name: None,
        // Full replies use the logged deployment. Only the calculator passes the hidden model_id.
        router_model_id: None,
    };
    diagnostics::record_diagnostic(recorder, log, &input);
}
