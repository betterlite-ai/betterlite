use std::str::FromStr as _;

use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_success::types::SuccessResult;
use rust_decimal::Decimal;

use super::answer_parts::answer_kind;
use super::{CostRecorder, RecordInput, RecordResponse};
use crate::cost::context::ProviderInference;
use crate::cost::usage::ResponseKind;
use crate::routes::CallType;

// Ports the success bodies' _response_cost_calculator(result=...): no cache flag, model name or router id.
pub async fn record_success<Inference>(
    recorder: &CostRecorder<'_, Inference>,
    state: &mut LoggingState,
    result: &SuccessResult,
) -> Option<Decimal>
where
    Inference: ProviderInference + Sync,
{
    let input = RecordInput {
        response: success_response(&state.call_type, result),
        cache_hit: None,
        litellm_model_name: None,
        router_model_id: None,
    };
    recorder.record(state, input).await
}

// A typed reply reads as the answer its call type names; a call type LiteLLM does not know leaves a mapping.
#[must_use]
pub fn success_response<'result>(
    call_type: &str,
    result: &'result SuccessResult,
) -> RecordResponse<'result> {
    match result {
        SuccessResult::Chat(body) | SuccessResult::Embeddings(body) => {
            match CallType::from_str(call_type) {
                Ok(call) => RecordResponse::Body {
                    kind: answer_kind(call),
                    body,
                },
                Err(_unknown) => RecordResponse::Json(body),
            }
        }
        SuccessResult::Chunk(body) => RecordResponse::Body {
            kind: ResponseKind::ChatStream,
            body,
        },
        SuccessResult::Other(body) => RecordResponse::Json(body),
    }
}
