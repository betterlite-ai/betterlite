use serde::{Deserialize, Serialize};

pub const AUTO_ROUTER_MODEL_PREFIX: &str = "auto_router/";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StrategyRouterKind {
    Semantic,
    Complexity,
    Adaptive,
    Quality,
}

// a reserved name is matched by prefix, and everything else under the prefix is a semantic router
#[must_use]
pub fn classify_strategy_router_model(model: &str) -> Option<StrategyRouterKind> {
    let remainder = model.strip_prefix(AUTO_ROUTER_MODEL_PREFIX)?;
    if remainder.starts_with("complexity_router") {
        return Some(StrategyRouterKind::Complexity);
    }
    if remainder.starts_with("adaptive_router") {
        return Some(StrategyRouterKind::Adaptive);
    }
    if remainder.starts_with("quality_router") {
        return Some(StrategyRouterKind::Quality);
    }
    Some(StrategyRouterKind::Semantic)
}

mod tests;
