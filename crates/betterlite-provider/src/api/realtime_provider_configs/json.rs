use betterlite_core::api::realtime_contracts::events::{
    RealtimeResponseTransformInput, RealtimeResponseTypedDict,
};
use betterlite_core::api::responses_json::{decision_prompt, prompt_decision};
use betterlite_models::decisions::Json as ContractJson;
use betterlite_vertex::gemini_live_frames::state::{CallerState, FrameResponse};
use serde::Serialize;
use serde::de::DeserializeOwned;

// a struct the live parts build reaches the contract through its JSON text, which keeps the field order to_string writes
pub fn contract_value<Source, Contract>(value: &Source) -> Result<Contract, serde_json::Error>
where
    Source: Serialize,
    Contract: DeserializeOwned,
{
    let text = serde_json::to_string(value)?;
    let contract = serde_json::from_str(&text)?;
    Ok(contract)
}

// the relay's state goes into the frames transform as the prompts Json it speaks
#[must_use]
pub fn caller_state(input: &RealtimeResponseTransformInput) -> CallerState {
    CallerState {
        output_item_id: input.current_output_item_id.clone(),
        response_id: input.current_response_id.clone(),
        conversation_id: input.current_conversation_id.clone(),
        delta_chunks: input
            .current_delta_chunks
            .as_ref()
            .map(|chunks| chunks.iter().map(decision_prompt).collect()),
        item_chunks: input
            .current_item_chunks
            .as_ref()
            .map(|chunks| chunks.iter().map(decision_prompt).collect()),
        delta_type: input.current_delta_type,
        session_configuration_request: input.session_configuration_request.clone(),
    }
}

// and the transform's answer goes back out as the contract's response, one relay state field per field
#[must_use]
pub fn response_typed_dict(answer: FrameResponse) -> RealtimeResponseTypedDict {
    let FrameResponse { events, state } = answer;
    RealtimeResponseTypedDict {
        response: ContractJson::List(events.iter().map(prompt_decision).collect()),
        current_output_item_id: state.output_item_id,
        current_response_id: state.response_id,
        current_delta_chunks: state
            .delta_chunks
            .as_ref()
            .map(|chunks| chunks.iter().map(prompt_decision).collect()),
        current_conversation_id: state.conversation_id,
        current_item_chunks: state
            .item_chunks
            .as_ref()
            .map(|chunks| chunks.iter().map(prompt_decision).collect()),
        current_delta_type: state.delta_type,
        session_configuration_request: state.session_configuration_request,
    }
}
