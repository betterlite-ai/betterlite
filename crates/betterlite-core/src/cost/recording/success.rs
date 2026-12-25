use std::str::FromStr as _;

use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_models::decisions::Json;
use rust_decimal::Decimal;

use super::answer_parts::answer_kind;
use super::{CostRecorder, RecordInput, RecordResponse, flow};
use crate::cost::context::ProviderInference;
use crate::cost::realtime::error::RealtimeCostError;
use crate::cost::realtime::{Event, RealtimeBilling, realtime_stream, responses_ws};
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
    let session = match session_billing(&state.call_type, result) {
        Ok(session) => session,
        Err(error) => {
            flow::preparation_failure(state, &error.to_string());
            return None;
        }
    };
    let response = session.as_ref().map_or_else(
        || success_response(&state.call_type, result),
        RecordResponse::Realtime,
    );
    let input = RecordInput {
        response,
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

// Ports normalize_logging_result: only a list logged by a realtime or Responses websocket call becomes its session.
fn session_billing(
    call_type: &str,
    result: &SuccessResult,
) -> Result<Option<RealtimeBilling>, RealtimeCostError> {
    let SuccessResult::Other(Json::List(items)) = result else {
        return Ok(None);
    };
    let Ok(call) = CallType::from_str(call_type) else {
        return Ok(None);
    };
    let realtime = call == CallType::PrivateArealtime;
    if !realtime && call != CallType::PrivateAresponsesWebsocket {
        return Ok(None);
    }
    let mut events: Vec<Event> = Vec::with_capacity(items.len());
    for item in items {
        let Json::Object(event) = item else {
            return Err(RealtimeCostError::Shape {
                field: "result",
                expected: "a list of event objects",
            });
        };
        events.push(event.clone());
    }
    let billing = if realtime {
        realtime_stream::billing(events)?
    } else {
        responses_ws::billing(events)?
    };
    Ok(Some(billing))
}
