use std::collections::BTreeMap;

use betterlite_config::loader::startup::process_environment;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::types::Config;
use betterlite_router::catalog_updates::entries::ModelEntry;
use betterlite_router::retry_policy::policy::RetryPolicy;
use betterlite_router::strategy_dispatch::strategy::RoutingStrategy;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_sdk::router_completion::RouterSettings;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use indexmap::IndexMap;
use jiff::tz::TimeZoneDatabase;

use super::convert::ConvertError;

mod entries;
mod parse;
mod retry;

#[cfg(test)]
pub(crate) use entries::sanitized_entry;
#[cfg(test)]
pub(crate) use parse::present;

pub(crate) struct RouterConfig {
    pub(crate) config: Config,
    pub(crate) parts: RouterParts,
    pub(crate) settings: RouterSettings,
    pub(crate) routing_strategy: RoutingStrategy,
    pub(crate) retry_policy: Option<RetryPolicy>,
    pub(crate) environment: BTreeMap<String, String>,
}

pub(crate) fn parse(text: &str) -> Result<RouterConfig, ConvertError> {
    parse_with_environment(text, process_environment())
}

pub(crate) fn parse_with_environment(
    text: &str,
    environment: BTreeMap<String, String>,
) -> Result<RouterConfig, ConvertError> {
    let fields = parse::read_settings(text)?;
    let entries = entries::model_entries(&fields)?;
    let strategy = parse::routing_strategy(&fields)?;
    let lists = parse::fallback_lists(&fields)?;
    let timeout = parse::default_timeout(&fields)?;
    let config = parse::load_config(&fields, &entries, &strategy, &environment)?;
    let settings = parse::sdk_settings(&fields, &config, timeout, lists)?;
    let retry_policy = retry::retry_policy(&fields)?;
    let parts = router_parts(entries, &config, &settings, &environment);
    Ok(RouterConfig {
        config,
        parts,
        settings,
        routing_strategy: strategy,
        retry_policy,
        environment,
    })
}

fn router_parts(
    entries: Vec<ModelEntry>,
    config: &Config,
    settings: &RouterSettings,
    environment: &BTreeMap<String, String>,
) -> RouterParts {
    RouterParts {
        entries,
        settings: (*config.router_settings).clone(),
        model_group_alias: IndexMap::new(),
        routing_groups: None,
        search_tools: Vec::new(),
        cache_responses: settings.cache_responses,
        environment: environment.clone(),
        construction: RouterConstruction::read(&SecretLookup::environment_only(), environment),
        timezones: TimeZoneDatabase::from_env(),
    }
}
