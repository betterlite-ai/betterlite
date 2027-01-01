use betterlite_config::types::Config;
use betterlite_models::decisions::Json;
use betterlite_router::strategy_dispatch::args::UsageArgs;
use betterlite_router::strategy_dispatch::strategy::RoutingStrategy;

use crate::routing::strategy_dispatch::strategy_from_config;
use crate::routing::usage_routing::resolve;

// Router.__init__ registers the configured strategy's selector, then _replace_routing_groups each group's in config order
#[must_use]
pub fn registration_order(config: &Config) -> Vec<RoutingStrategy> {
    let mut order = vec![strategy_from_config(
        config.router_settings.routing_strategy,
    )];
    let groups = config.sections.routing_groups.as_deref();
    for group in groups.into_iter().flat_map(|settings| &settings.groups) {
        let Ok(kind) = RoutingStrategy::parse(&group.routing_strategy) else {
            continue;
        };
        if !order.contains(&kind) {
            order.push(kind);
        }
    }
    order
}

// the class-name dedup keeps the first LowestTPMLoggingHandler, so its ttl comes from the selector that registered first
#[must_use]
pub fn usage_ttl(config: &Config) -> i64 {
    let configured = strategy_from_config(config.router_settings.routing_strategy);
    if configured == RoutingStrategy::UsageBasedRouting {
        return resolve(&config.sections.usage_routing).ttl_seconds;
    }
    let declared = UsageArgs::default().ttl_seconds;
    let groups = config.sections.routing_groups.as_deref();
    let first = groups
        .into_iter()
        .flat_map(|settings| &settings.groups)
        .find(|group| {
            RoutingStrategy::parse(&group.routing_strategy)
                .is_ok_and(|kind| kind == RoutingStrategy::UsageBasedRouting)
        });
    let Some(group) = first else {
        return declared;
    };
    match group
        .routing_strategy_args
        .as_ref()
        .and_then(|args| args.get("ttl"))
    {
        Some(Json::Number(ttl)) => ttl.as_i64().unwrap_or(declared),
        Some(Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_))
        | None => declared,
    }
}
