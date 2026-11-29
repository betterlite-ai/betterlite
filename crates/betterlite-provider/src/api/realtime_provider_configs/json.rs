use betterlite_core::api::realtime_contracts::events::{
    RealtimeResponseTransformInput, RealtimeResponseTypedDict,
};
use betterlite_models::decisions::Json as ContractJson;
use betterlite_prompts::arguments::json::Json as WireJson;
use betterlite_vertex::gemini_live_frames::state::{CallerState, FrameResponse};
use serde::Serialize;
use serde::de::DeserializeOwned;

// the live parts speak the prompts Json and the realtime contract speaks the decisions one; both keep object order
#[must_use]
pub fn contract_json(value: &WireJson) -> ContractJson {
    match value {
        WireJson::Null => ContractJson::Null,
        WireJson::Bool(flag) => ContractJson::Bool(*flag),
        WireJson::Number(number) => ContractJson::Number(number.clone()),
        WireJson::Text(text) => ContractJson::Text(text.clone()),
        WireJson::List(items) => ContractJson::List(items.iter().map(contract_json).collect()),
        WireJson::Object(fields) => ContractJson::Object(
            fields
                .iter()
                .map(|(key, value)| (key.clone(), contract_json(value)))
                .collect(),
        ),
    }
}

#[must_use]
pub fn wire_json(value: &ContractJson) -> WireJson {
    match value {
        ContractJson::Null => WireJson::Null,
        ContractJson::Bool(flag) => WireJson::Bool(*flag),
        ContractJson::Number(number) => WireJson::Number(number.clone()),
        ContractJson::Text(text) => WireJson::Text(text.clone()),
        ContractJson::List(items) => WireJson::List(items.iter().map(wire_json).collect()),
        ContractJson::Object(fields) => WireJson::Object(
            fields
                .iter()
                .map(|(key, value)| (key.clone(), wire_json(value)))
                .collect(),
        ),
    }
}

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
            .map(|chunks| chunks.iter().map(wire_json).collect()),
        item_chunks: input
            .current_item_chunks
            .as_ref()
            .map(|chunks| chunks.iter().map(wire_json).collect()),
        delta_type: input.current_delta_type,
        session_configuration_request: input.session_configuration_request.clone(),
    }
}

// and the transform's answer goes back out as the contract's response, one relay state field per field
#[must_use]
pub fn response_typed_dict(answer: FrameResponse) -> RealtimeResponseTypedDict {
    let FrameResponse { events, state } = answer;
    RealtimeResponseTypedDict {
        response: ContractJson::List(events.iter().map(contract_json).collect()),
        current_output_item_id: state.output_item_id,
        current_response_id: state.response_id,
        current_delta_chunks: state
            .delta_chunks
            .as_ref()
            .map(|chunks| chunks.iter().map(contract_json).collect()),
        current_conversation_id: state.conversation_id,
        current_item_chunks: state
            .item_chunks
            .as_ref()
            .map(|chunks| chunks.iter().map(contract_json).collect()),
        current_delta_type: state.delta_type,
        session_configuration_request: state.session_configuration_request,
    }
}
