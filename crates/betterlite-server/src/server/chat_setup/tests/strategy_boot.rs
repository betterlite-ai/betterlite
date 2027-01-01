use std::collections::BTreeMap;

use rstest::rstest;

use crate::app::inference::router_completion::tests::{install_router, state_from};

// every routing_strategy LiteLLM's Router accepts starts the chat executor, the routing runtime and the router
#[rstest]
#[case::simple_shuffle("simple-shuffle")]
#[case::least_busy("least-busy")]
#[case::usage_based("usage-based-routing")]
#[case::usage_based_v2("usage-based-routing-v2")]
#[case::latency_based("latency-based-routing")]
#[case::cost_based("cost-based-routing")]
#[case::lar1("lar1")]
#[tokio::test]
async fn strategy_boots_the_chat_router(#[case] strategy: &str) {
    let source = format!(
        "model_list:\n  - model_name: chat\n    model_info:\n      id: dep-a\n    litellm_params:\n      model: openai/gpt-4o\n      api_key: key\nrouter_settings:\n  routing_strategy: {strategy}\n"
    );
    let state = state_from(&source, &BTreeMap::new());
    assert!(install_router(&state, false));
}
