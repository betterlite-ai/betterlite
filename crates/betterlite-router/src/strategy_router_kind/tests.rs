#![cfg(test)]

use super::{AUTO_ROUTER_MODEL_PREFIX, StrategyRouterKind, classify_strategy_router_model};

#[test]
fn the_prefix_is_the_reserved_auto_router_name() {
    assert_eq!(AUTO_ROUTER_MODEL_PREFIX, "auto_router/");
}

#[test]
fn a_child_name_selects_its_router_kind() {
    assert_eq!(
        classify_strategy_router_model("auto_router/complexity_router/tier-one"),
        Some(StrategyRouterKind::Complexity)
    );
    assert_eq!(
        classify_strategy_router_model("auto_router/adaptive_router"),
        Some(StrategyRouterKind::Adaptive)
    );
    assert_eq!(
        classify_strategy_router_model("auto_router/quality_router"),
        Some(StrategyRouterKind::Quality)
    );
    // anything else under the prefix is the semantic router
    assert_eq!(
        classify_strategy_router_model("auto_router/auto_router"),
        Some(StrategyRouterKind::Semantic)
    );
}

#[test]
fn a_model_outside_the_prefix_is_not_a_strategy_router() {
    assert_eq!(classify_strategy_router_model("gpt-4o"), None);
    assert_eq!(classify_strategy_router_model(""), None);
}
