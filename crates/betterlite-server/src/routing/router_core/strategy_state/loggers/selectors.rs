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

// Class-name deduplication keeps the default selector or the first usage group, even when its TTL was omitted.
#[must_use]
pub fn usage_ttl(config: &Config) -> i64 {
    if strategy_from_config(config.router_settings.routing_strategy)
        == RoutingStrategy::UsageBasedRouting
    {
        return resolve(&config.sections.usage_routing).ttl_seconds;
    }
    let groups = config.sections.routing_groups.as_deref();
    let ttl = groups
        .into_iter()
        .flat_map(|settings| &settings.groups)
        .find(|group| group.routing_strategy == RoutingStrategy::UsageBasedRouting.wire_name())
        .and_then(|group| group.routing_strategy_args.as_ref())
        .and_then(|args| args.get("ttl"));
    if let Some(Json::Number(seconds)) = ttl
        && let Some(value) = seconds.as_i64()
    {
        return value;
    }
    UsageArgs::default().ttl_seconds
}
