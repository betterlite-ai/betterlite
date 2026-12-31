use betterlite_models::decisions::Json;

use super::builders::{body_json, call, field, json, object, prompt_json, run_create, text, tools};
use super::support::{Harness, NoInterception, Nothing, OK_RESPONSE, RecordingBridge, Rig, Seams};

const MCP_TOOLS: &str = r#"[{"type":"mcp","server_label":"docs","server_url":"https://mcp.example.test/sse","headers":{"Authorization":"Bearer sentinel-0011"},"authorization":"sentinel-0012"}]"#;
const MASKED_TOOLS: &str = r#"[{"type":"mcp","server_label":"docs","server_url":"https://mcp.example.test/sse","headers":{"Authorization":"Bear************0011"},"authorization":"sent*****0012"}]"#;

#[tokio::test]
async fn responses_logging_masks_tool_credentials() {
    let rig = Rig::new();
    rig.wire.queue(200, OK_RESPONSE);
    let gateway = NoInterception;
    let bridge = RecordingBridge::new(&rig.events);
    let nothing = Nothing;
    let seams = Seams::new(&rig, &nothing, &gateway, &bridge);
    let mut request = call("openai/gpt-4o");
    request.tools = Some(tools(MCP_TOOLS));
    request.extra_body = Some(object(&prompt_json(r#"{"api_key":"sentinel-0013"}"#)));
    let mut harness = Harness::new();
    run_create(&seams.deps(), &request, &mut harness)
        .await
        .expect("the create with an MCP tool answers");
    let state = &harness.state;
    assert_eq!(
        state.optional_params.get("tools"),
        Some(&json(MASKED_TOOLS))
    );
    assert_eq!(state.litellm_params.get("tools"), Some(&json(MASKED_TOOLS)));
    assert_eq!(
        state.model_call_details.get("tools"),
        Some(&json(MASKED_TOOLS))
    );
    assert!(!format!("{:?}", state.optional_params).contains("sentinel"));
    assert!(!format!("{:?}", state.litellm_params).contains("sentinel"));
    assert!(!format!("{:?}", state.model_call_details).contains("sentinel"));
    let Some(Json::Object(args)) = state.model_call_details.get("additional_args") else {
        panic!("pre_call records its additional arguments");
    };
    let Some(Json::Object(recorded)) = args.get("complete_input_dict") else {
        panic!("pre_call records the provider body");
    };
    assert_eq!(
        recorded.get("api_key"),
        Some(&Json::Text(String::from("sent*****0013")))
    );
    let body = object(&body_json(&rig.wire.requests()[0]));
    assert_eq!(field(&body, "tools"), &prompt_json(MCP_TOOLS));
    assert_eq!(text(&body, "api_key"), "sentinel-0013");
}
