#![cfg(test)]

use betterlite_error::error::class_message;
use betterlite_sdk::call_setup::RequestMap;

use super::stamp;
use crate::app::inference::attempt_metadata::tests::logging;

// the kwargs an embedding attempt hands its executor once _update_kwargs_with_deployment merged the pick in
const ATTEMPT: &str = r#"{"model":"openai/text-embedding-3-small","api_base":"http://127.0.0.1:1/v1","input":["hi"],"model_info":{"id":"embed-one"},"metadata":{"model_group":"embed","deployment":"openai/text-embedding-3-small"}}"#;

#[test]
fn stamp_writes_the_picked_deployment_onto_the_state() {
    let handle = logging(0.0);
    let request: RequestMap = serde_json::from_str(ATTEMPT).unwrap();
    stamp(&handle, &request).unwrap();
    let state = handle.state.lock().unwrap();
    assert_eq!(state.model, "openai/text-embedding-3-small");
    let written = &state.litellm_params;
    assert_eq!(written.get("model_info"), request.get("model_info"));
    assert_eq!(written.get("metadata"), request.get("metadata"));
    assert_eq!(written.get("api_base"), request.get("api_base"));
    assert_eq!(written.get("input"), None);
}

#[test]
fn stamp_without_a_text_model_leaves_the_state_alone() {
    let handle = logging(0.0);
    let before = handle.state.lock().unwrap().litellm_params.clone();
    let mut request: RequestMap = serde_json::from_str(ATTEMPT).unwrap();
    request.shift_remove("model");
    let class = stamp(&handle, &request).unwrap_err();
    assert_eq!(class_message(&class), "the model value must be a string");
    assert_eq!(handle.state.lock().unwrap().litellm_params, before);
    assert_eq!(handle.state.lock().unwrap().model, "gpt-4o");
}
