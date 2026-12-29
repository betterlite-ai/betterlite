use std::collections::BTreeMap;

use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::types::RouterSettings;
use betterlite_router::catalog_updates::entries::ModelEntry;
use betterlite_router_ports::proxy_router::model_info::SelfHostedLookups;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_router_ports::proxy_router::router::{LiveRouterSources, ProxyRouter};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server::proxy_router::handle::RouterHandle;
use indexmap::IndexMap;
use jiff::tz::TimeZoneDatabase;

use super::split_deployment;
use crate::db_object_sync::search_tools::config::ConfigSearchTool;
use crate::db_object_sync::search_tools::merge::{merge_search_tools, router_entries};
use crate::deployment_sync::ports::RouterBuild;

// _update_llm_router's first load: Router(...) over the database deployments and search tools, installed while the handle is empty.
#[rustfmt::skip]
pub(super) fn build_router(
    handle: &RouterHandle,
    build: RouterBuild,
    environment: &BTreeMap<String, String>,
    secrets: &SecretLookup,
    lookups: &SelfHostedLookups,
) {
    if handle.get().is_some() {
        tracing::debug!("the router is already installed; deployments are updated in place");
        return;
    }
    let entries: Vec<ModelEntry> = build.deployments.into_iter().filter_map(split_deployment)
        .map(|parts| ModelEntry {
            model_name: parts.model_name, litellm_params: parts.litellm_params,
            model_info: parts.model_info, extra: parts.extra,
        })
        .collect();
    let tools = build.search_tools.unwrap_or_default();
    let construction = RouterConstruction::read(secrets, environment);
    let parts = RouterParts {
        entries,
        generated_ids: Vec::new(),
        settings: RouterSettings::default(),
        model_group_alias: IndexMap::new(),
        routing_groups: None,
        search_tools: router_entries(merge_search_tools(&tools, &[])),
        cache_responses: false,
        environment: environment.clone(),
        construction,
        timezones: TimeZoneDatabase::from_env(),
    };
    let sources = LiveRouterSources {
        model_cost: handle.cost_store(),
        lookups: lookups.clone(),
    };
    match ProxyRouter::build_live(parts, sources) {
        Ok(router) => {
            if !handle.install(router) {
                tracing::debug!("another load installed the router first");
            }
        }
        Err(error) => tracing::error!(error = %error, "the database models could not build the router"),
    }
}

// update_router_search_tools: the config tools replace the list the live router reads.
#[rustfmt::skip]
pub(super) fn replace_search_tools(handle: &RouterHandle, tools: &[ConfigSearchTool]) {
    let Some(router) = handle.get() else {
        tracing::debug!("no router is installed yet; search tools wait for the first build");
        return;
    };
    router.search_tools.replace(router_entries(merge_search_tools(tools, &[])));
}
