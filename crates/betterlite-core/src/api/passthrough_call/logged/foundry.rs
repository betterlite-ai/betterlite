use betterlite_foundry::passthrough::logging::FoundryRelayedLog;
use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_logging::passthrough_logging_state::response::PassThroughResponse;
use betterlite_openai::passthrough::transformation::types::RelayCallType;

use super::super::logging::json;
use super::{azure_result, relay_result};

// Azure AI's logged reply: the Azure projection and relay shapes reuse Azure's, the rest is Foundry's
pub(super) fn foundry_result(
    logged: FoundryRelayedLog,
    call_type: Option<RelayCallType>,
) -> Option<SuccessResult> {
    match logged {
        FoundryRelayedLog::Azure(azure) => azure_result(azure, call_type),
        FoundryRelayedLog::Ocr(response) => serde_json::to_value(&response)
            .ok()
            .map(|value| json(&value))
            .map(SuccessResult::Other),
        FoundryRelayedLog::Relay(body) => Some(relay_result(&body, call_type)),
        FoundryRelayedLog::Standard(object) => {
            Some(SuccessResult::from(PassThroughResponse::Standard(object)))
        }
    }
}
