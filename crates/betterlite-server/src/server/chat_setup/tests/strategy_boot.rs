use std::collections::BTreeMap;

use betterlite_config::loader::ConfigLoader;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;

use crate::app::inference::router_completion::tests::{install_router, state_from};
use crate::routing::strategy_dispatch::strategy_from_config;
use crate::server::chat_setup::{ChatSetupError, chat_executor};

const DEPLOYMENT: &str = "model_list:\n  - model_name: chat\n    model_info:\n      id: dep-a\n    litellm_params:\n      model: openai/gpt-4o\n      api_key: key\n";

// every routing_strategy LiteLLM's Router accepts starts the chat executor, the routing runtime and the router
#[rstest]
#[case::simple_shuffle("simple-shuffle")]
#[case::least_busy("least-busy")]
#[case::usage_based("usage-based-routing")]
#[case::usage_based_v2("usage-based-routing-v2")]
#[case::latency_based("latency-based-routing")]
#[case::cost_based("cost-based-routing")]
#[case::lar1("lar1")]
#[case::provider_budget("provider-budget-routing")]
#[tokio::test]
async fn strategy_boots_the_chat_router(#[case] strategy: &str) {
    let source = format!("{DEPLOYMENT}router_settings:\n  routing_strategy: {strategy}\n");
    let state = state_from(&source, &BTreeMap::new());
    assert!(install_router(&state, false));
    let configured = strategy_from_config(state.config.router_settings.routing_strategy);
    assert_eq!(configured.wire_name(), strategy);
}

// Router.__init__ builds a usage group's LowestTPMLoggingHandler, whose RoutingArgs refuse a ttl that isn't seconds
#[rstest]
#[case::refused("soon", false)]
#[case::seconds("5", true)]
fn chat_setup_checks_the_usage_group_ttl(#[case] ttl: &str, #[case] starts: bool) {
    let source = format!(
        "{DEPLOYMENT}router_settings:\n  routing_groups:\n    - group_name: pool\n      models: [chat]\n      routing_strategy: usage-based-routing\n      routing_strategy_args:\n        ttl: {ttl}\n"
    );
    let loader = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    };
    let config = loader.load(&source).unwrap();
    let built = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(1_u64));
    assert_eq!(built.is_ok(), starts);
    if let Err(error) = built {
        assert!(matches!(error, ChatSetupError::UsageTtl { .. }), "{error}");
    }
}
