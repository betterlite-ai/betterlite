use betterlite_core::api::realtime_contracts::events::{
    AllDeltaType, RealtimeResponseTransformInput,
};
use betterlite_models::decisions::Json as ContractJson;
use betterlite_prompts::arguments::json::Json as WireJson;
use betterlite_vertex::gemini_live_frames::state::{CallerState, FrameResponse};
use rstest::rstest;

use super::super::json::{
    caller_state, contract_json, contract_value, response_typed_dict, wire_json,
};

const EVERY_VALUE: [&str; 6] = [
    "null",
    "true",
    "7",
    r#""text""#,
    r#"[1, false, null]"#,
    r#"{"a": 1, "b": [true]}"#,
];

fn wire(source: &str) -> WireJson {
    serde_json::from_str(source).expect("the wire JSON parses")
}

fn contract(source: &str) -> ContractJson {
    serde_json::from_str(source).expect("the contract JSON parses")
}

#[rstest]
#[case::null("null")]
#[case::bool("true")]
#[case::number("7")]
#[case::text(r#""text""#)]
#[case::list(r#"[1, false, null]"#)]
#[case::object(r#"{"a": 1, "b": [true]}"#)]
fn every_value_crosses_between_the_two_json_types(#[case] source: &str) {
    let expected = contract(source);
    assert_eq!(contract_json(&wire(source)), expected, "{source}");
    assert_eq!(wire_json(&expected), wire(source), "{source}");
}

#[test]
fn a_struct_crosses_through_its_json_text() {
    let source = contract(r#"{"type": "duration", "seconds": 2.0}"#);
    let typed: ContractJson = contract_value(&source).expect("the value crosses");
    assert_eq!(typed, source);
}

#[test]
fn the_caller_state_crosses_into_the_live_types() {
    let chunks = EVERY_VALUE.map(wire).to_vec();
    let input = RealtimeResponseTransformInput {
        session_configuration_request: Some(r#"{"setup":{}}"#.to_owned()),
        current_output_item_id: Some("item-1".to_owned()),
        current_response_id: Some("resp-1".to_owned()),
        current_delta_chunks: Some(EVERY_VALUE.map(contract).to_vec()),
        current_item_chunks: Some(chunks.clone()),
        current_conversation_id: Some("conv-1".to_owned()),
        current_delta_type: Some(AllDeltaType::Audio),
    };
    let state = caller_state(&input);
    assert_eq!(state.output_item_id.as_deref(), Some("item-1"));
    assert_eq!(state.response_id.as_deref(), Some("resp-1"));
    assert_eq!(state.conversation_id.as_deref(), Some("conv-1"));
    assert_eq!(state.delta_type, Some(AllDeltaType::Audio));
    assert_eq!(
        state.session_configuration_request.as_deref(),
        Some(r#"{"setup":{}}"#)
    );
    assert_eq!(state.delta_chunks, Some(chunks.clone()));
    assert_eq!(state.item_chunks, Some(chunks));
}

#[test]
fn the_frame_response_crosses_back_to_the_contract() {
    let chunks = EVERY_VALUE.map(wire).to_vec();
    let answer = response_typed_dict(FrameResponse {
        events: chunks.clone(),
        state: CallerState {
            output_item_id: Some("item-1".to_owned()),
            response_id: Some("resp-1".to_owned()),
            conversation_id: Some("conv-1".to_owned()),
            delta_chunks: Some(chunks.clone()),
            item_chunks: Some(chunks.clone()),
            delta_type: Some(AllDeltaType::Text),
            session_configuration_request: Some("request".to_owned()),
        },
    });
    assert_eq!(
        answer.response,
        ContractJson::List(EVERY_VALUE.map(contract).to_vec())
    );
    assert_eq!(answer.current_output_item_id.as_deref(), Some("item-1"));
    assert_eq!(answer.current_response_id.as_deref(), Some("resp-1"));
    assert_eq!(answer.current_conversation_id.as_deref(), Some("conv-1"));
    assert_eq!(answer.current_delta_type, Some(AllDeltaType::Text));
    assert_eq!(
        answer.session_configuration_request.as_deref(),
        Some("request")
    );
    assert_eq!(
        answer.current_delta_chunks,
        Some(EVERY_VALUE.map(contract).to_vec())
    );
    assert_eq!(
        answer.current_item_chunks,
        Some(EVERY_VALUE.map(contract).to_vec())
    );
}

#[test]
fn an_empty_state_crosses_as_none() {
    let input = super::support::transform_input();
    let state = caller_state(&input);
    assert_eq!(state, CallerState::default());
    let answer = response_typed_dict(FrameResponse {
        events: Vec::new(),
        state: CallerState::default(),
    });
    assert_eq!(answer.response, ContractJson::List(Vec::new()));
    assert_eq!(answer.current_delta_chunks, None);
    assert_eq!(answer.current_item_chunks, None);
    assert_eq!(answer.current_delta_type, None);
}
