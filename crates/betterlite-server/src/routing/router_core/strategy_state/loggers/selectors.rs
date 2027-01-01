pub mod error;

use std::collections::BTreeMap;

use betterlite_config::types::Config;
use betterlite_env::number;
use betterlite_models::decisions::Json;
use betterlite_router::strategy_dispatch::args::UsageArgs;
use betterlite_router::strategy_dispatch::strategy::RoutingStrategy;

use self::error::UsageTtlError;
use crate::routing::strategy_dispatch::strategy_from_config;
use crate::routing::usage_routing::resolve;

const ENVIRONMENT_PREFIX: &str = "os.environ/";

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

// every usage group's ttl must read as seconds, and the class-name dedup keeps the first LowestTPMLoggingHandler, so its ttl is the one used
pub fn usage_ttl(
    config: &Config,
    environment: &BTreeMap<String, String>,
) -> Result<i64, UsageTtlError> {
    let declared = UsageArgs::default().ttl_seconds;
    let groups = config.sections.routing_groups.as_deref();
    let mut first = None;
    for (index, group) in groups
        .into_iter()
        .flat_map(|settings| &settings.groups)
        .enumerate()
    {
        let usage = RoutingStrategy::parse(&group.routing_strategy)
            .is_ok_and(|kind| kind == RoutingStrategy::UsageBasedRouting);
        if !usage {
            continue;
        }
        let args = group.routing_strategy_args.as_ref();
        let ttl = group_ttl(
            index,
            args.and_then(|fields| fields.get("ttl")),
            environment,
        )?;
        if first.is_none() {
            first = Some(ttl.unwrap_or(declared));
        }
    }
    let configured = strategy_from_config(config.router_settings.routing_strategy);
    if configured == RoutingStrategy::UsageBasedRouting {
        return Ok(resolve(&config.sections.usage_routing).ttl_seconds);
    }
    Ok(first.unwrap_or(declared))
}

// proxy_server resolves an os.environ/ reference before RoutingArgs reads the int; absent, null or an empty variable keep the default
fn group_ttl(
    index: usize,
    value: Option<&Json>,
    environment: &BTreeMap<String, String>,
) -> Result<Option<i64>, UsageTtlError> {
    let text = match value {
        None | Some(Json::Null) => return Ok(None),
        Some(Json::Number(given)) => {
            let seconds = given.as_i64().filter(|whole| *whole >= 0);
            return seconds.map(Some).ok_or(UsageTtlError::NotSeconds { index });
        }
        Some(Json::Text(text)) => text,
        Some(Json::Bool(_) | Json::List(_) | Json::Object(_)) => {
            return Err(UsageTtlError::NotSeconds { index });
        }
    };
    let Some(variable) = text.strip_prefix(ENVIRONMENT_PREFIX) else {
        let seconds = text
            .parse::<u64>()
            .ok()
            .and_then(|whole| i64::try_from(whole).ok());
        return seconds.map(Some).ok_or(UsageTtlError::NotSeconds { index });
    };
    let Some(found) = environment.get(variable) else {
        return Err(UsageTtlError::MissingEnvironment {
            index,
            variable: variable.to_owned(),
        });
    };
    match number::<i64>(variable, found)? {
        Some(seconds) if seconds >= 0 => Ok(Some(seconds)),
        Some(_) => Err(UsageTtlError::NotSeconds { index }),
        None => Ok(None),
    }
}
