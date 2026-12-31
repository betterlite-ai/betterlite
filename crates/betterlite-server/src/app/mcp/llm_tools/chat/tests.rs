#![cfg(test)]

use std::time::UNIX_EPOCH;

use betterlite_context::call_context::{CallContext, CallInputs};
use uuid::Uuid;

use super::{CallMode, IndexMap, InitialCall, JsonValue, Plan, encode_chunk};

#[test]
fn empty_listing_frame() {
    let context = CallContext::start(CallInputs {
        now: || UNIX_EPOCH,
        id: Uuid::nil,
        deadline: None,
        privacy: false,
    });
    let plan = Plan {
        initial: InitialCall {
            model: "mcp-model".to_owned(),
            messages: Vec::new(),
            tools: None,
            stream: true,
            skip_mcp_handler: true,
            mock_tool_calls: None,
            parameters: IndexMap::new(),
        },
        request: serde_json::from_str("{}").unwrap(),
        follow_up: None,
        mode: CallMode::Metadata,
        openai_tools: Vec::new(),
        discovery: None,
        call_state: *context.view().state,
        diagnostics: Vec::new(),
    };
    let chunk = serde_json::from_str(
        r#"{"hidden_params":{"private":true},"choices":[{"finish_reason":"stop","delta":{"provider_specific_fields":{"existing":true}}}]}"#,
    )
    .unwrap();
    let bytes = encode_chunk(&plan, chunk).unwrap();
    let frame = str::from_utf8(&bytes).unwrap();
    let data = frame.strip_prefix("data: ").unwrap();
    let payload: JsonValue = serde_json::from_str(data.strip_suffix("\n\n").unwrap()).unwrap();
    assert!(payload.get("hidden_params").is_none());
    assert!(payload.get("provider_specific_fields").is_none());
    let metadata = &payload["choices"][0]["delta"]["provider_specific_fields"];
    assert_eq!(metadata["existing"].as_bool(), Some(true));
    assert!(metadata.get("mcp_list_tools").is_none());
}
