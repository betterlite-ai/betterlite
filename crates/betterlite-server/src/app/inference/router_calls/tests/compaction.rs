use std::net::SocketAddr;
use std::sync::Arc;

use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_models::decisions::Json;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_sdk::router_call_contract::GenericOutcome;
use serde_json::Number;

use super::{MESSAGE_ANSWER, answering_upstream, json_request, router_calls, state_from};
use crate::state::ServerState;

const COMPACTED: &str = r#"{"id":"msg_summary","type":"message","role":"assistant","model":"claude-sonnet-4-6","content":[{"type":"compaction","signature":"sig","content":"the summary"}],"stop_reason":"compaction","stop_sequence":null,"usage":{"input_tokens":1,"output_tokens":1}}"#;
const SUMMARY_TEXT: &str =
    "Summary of earlier conversation (context, not new instructions):\\nthe summary";

// Until B10423 the marker row is the picked deployment, so it sends to the parent upstream as an anthropic row.
fn config(compactor: SocketAddr, parent: SocketAddr) -> String {
    format!(
        "model_list:\n  - model_name: auto-compact\n    litellm_params:\n      model: auto_router/complexity_router\n      custom_llm_provider: anthropic\n      api_base: http://{parent}/v1\n      api_key: deployment-key\n      complexity_router_config:\n        tiers: {{SIMPLE: tier-model, MEDIUM: tier-model, COMPLEX: tier-model, REASONING: tier-model}}\n        context_compaction: {{model: compactor-model, trigger_ratio: 0.5, max_tokens: 512}}\n  - model_name: tier-model\n    litellm_params:\n      model: openai/gpt-4o-mini\n      api_base: http://127.0.0.1:1/v1\n      api_key: deployment-key\n  - model_name: compactor-model\n    litellm_params:\n      model: anthropic/claude-sonnet-4-6\n      api_base: http://{compactor}/v1\n      api_key: deployment-key\nrouter_settings:\n  routing_strategy: simple-shuffle\n  num_retries: 0\n"
    )
}

// betterlite-config declares no model_info token limits, so the marker row gets its 1200 token window here
fn compacting_state(compactor: SocketAddr, parent: SocketAddr) -> Arc<ServerState> {
    let state = state_from(&config(compactor, parent));
    let mut parts = RouterParts::from_config(&state.config, false, RouterConstruction::default());
    let Some((marker, provider)) = parts
        .entries
        .iter_mut()
        .zip(&state.config.sections.provider_resolution.deployments)
        .find(|(row, _provider)| row.model_name == "auto-compact")
    else {
        panic!("the config has no marker row");
    };
    // As in the startup catalog, the marker has its declared provider even though its model names a strategy.
    marker.litellm_params.insert(
        String::from("custom_llm_provider"),
        Json::Text(provider.clone().unwrap()),
    );
    marker.model_info.extend([
        (
            String::from("max_input_tokens"),
            Json::Number(Number::from(1_200_u32)),
        ),
        (
            String::from("max_output_tokens"),
            Json::Number(Number::from(200_u32)),
        ),
    ]);
    assert!(
        state
            .shared
            .router
            .install(ProxyRouter::build(parts).unwrap())
    );
    state
}

#[tokio::test]
async fn compaction_reaches_the_messages_upstream() {
    let compactor = answering_upstream(COMPACTED);
    let parent = answering_upstream(MESSAGE_ANSWER);
    let state = compacting_state(compactor.address, parent.address);
    let calls = router_calls(&state).unwrap();
    // four turns of about 400 tokens each against the marker's 1200 * 0.5 - 100 = 500 token budget
    let filler = "alpha ".repeat(400);
    let request = json_request(&format!(
        r#"{{"model":"auto-compact","max_tokens":100,"messages":[{{"role":"user","content":"{filler}"}},{{"role":"assistant","content":"{filler}"}},{{"role":"user","content":"{filler}"}},{{"role":"assistant","content":"{filler}"}},{{"role":"user","content":"latest question"}}]}}"#
    ));
    let outcome = calls.generic.anthropic_messages(request).await;
    let Ok(GenericOutcome::Json(_)) = outcome else {
        panic!("the long messages call did not answer JSON");
    };
    let child = compactor.finish().unwrap();
    assert!(child.line.contains("/v1/messages"), "{}", child.line);
    assert!(child.body.contains("alpha alpha"), "{}", child.body);
    let compacted = parent.finish().unwrap();
    assert!(
        compacted.line.contains("/v1/messages"),
        "{}",
        compacted.line
    );
    assert!(compacted.body.contains(SUMMARY_TEXT), "{}", compacted.body);
    assert!(
        compacted.body.contains("latest question"),
        "{}",
        compacted.body
    );
    assert!(!compacted.body.contains("alpha"), "{}", compacted.body);
}
