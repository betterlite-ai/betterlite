use std::collections::BTreeMap;

use betterlite_config::loader::ConfigLoader;
use betterlite_models::decisions::Json;
use rstest::rstest;
use secrecy::ExposeSecret as _;
use serde_json::Number;

use crate::app::inference::router_completion::tests::startup::loaded_state;
use crate::app::inference::router_completion::tests::{install_router, state_from};
use crate::routing::router_core::strategy_state::loggers::SelectorLoggers;
use crate::routing::strategy_dispatch::strategy_from_config;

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

// Configuration references are resolved before the proxy applies its YAML environment exports.
#[rstest]
#[case::seconds("5", 5_i64)]
#[case::zero("0", 0_i64)]
#[case::empty_uses_default("", 60_i64)]
#[tokio::test]
async fn strategy_usage_group_keeps_the_ttl_from_before_exports(
    #[case] initial: &str,
    #[case] expected: i64,
) {
    let source = format!(
        "{DEPLOYMENT}environment_variables: {{USAGE_TTL: '30'}}\nrouter_settings:\n  routing_strategy: simple-shuffle\n  routing_groups:\n    - group_name: pool\n      models: [chat]\n      routing_strategy: usage-based-routing\n      routing_strategy_args: {{ttl: os.environ/USAGE_TTL}}\n"
    );
    let loader = ConfigLoader {
        lookup: BTreeMap::from([("USAGE_TTL".to_owned(), initial.to_owned())]),
    };
    let config = loader.load(&source).unwrap();
    let exported = config.environment_variables["USAGE_TTL"].as_ref().unwrap();
    assert_eq!(exported.expose_secret(), "30");
    let environment =
        BTreeMap::from([("USAGE_TTL".to_owned(), exported.expose_secret().to_owned())]);
    let state = loaded_state(&config, &environment);
    let logger = SelectorLoggers::of_server(&state).usage.unwrap();
    assert_eq!(logger.ttl_seconds, expected);
}

// Router.__init__ builds a usage group's LowestTPMLoggingHandler, whose RoutingArgs refuse a ttl that isn't seconds
#[rstest]
#[case::refused("soon", false)]
#[case::seconds("5", true)]
fn strategy_loader_checks_the_usage_group_ttl(#[case] ttl: &str, #[case] starts: bool) {
    let source = format!(
        "{DEPLOYMENT}router_settings:\n  routing_groups:\n    - group_name: pool\n      models: [chat]\n      routing_strategy: usage-based-routing\n      routing_strategy_args:\n        ttl: {ttl}\n"
    );
    let loader = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    };
    let loaded = loader.load(&source);
    if starts {
        let config = loaded.unwrap();
        let usage = config.sections.routing_groups.as_ref().unwrap();
        let args = usage.groups[0].routing_strategy_args.as_ref().unwrap();
        assert_eq!(args["ttl"], Json::Number(Number::from(5_i64)));
    } else {
        let error = loaded.unwrap_err();
        assert!(
            error
                .to_string()
                .contains("router_settings.routing_groups.0.routing_strategy_args.ttl"),
            "{error}"
        );
    }
}
