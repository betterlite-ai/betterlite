use std::sync::{Arc, PoisonError};

use betterlite_config::sections::budget_windows::Settings;
use betterlite_router::budget_windows::service::BudgetWindows;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use indexmap::IndexMap;
use tokio::runtime::Handle;

use super::later::install_later;
use super::limits::spec_budget;
use super::{config_ids, read_windows};
use crate::routing::budget_windows::PeriodParser;
use crate::state::ServerState;

// set_optional_pre_call_checks builds RouterBudgetLimiting once while the router has none, on the server's tracker since the router read is sync
pub(crate) fn install_applied(state: &ServerState, runtime: &Handle) {
    let slot = &state.routing_budgets;
    let mut later = slot.later.lock().unwrap_or_else(PoisonError::into_inner);
    let Some(context) = later.context.clone() else {
        return;
    };
    if later.queued.is_some() || slot.current.load().is_some() {
        return;
    }
    later.queued = Some(IndexMap::new());
    drop(later);
    let install = install_later(Arc::clone(&context));
    let _install = context.tasks.spawn_on(install, runtime);
}

// RouterBudgetLimiting(provider_budget_config=self.provider_budget_config, model_list=self.model_list): the config's provider and tag budgets, and the deployment budgets of the router's rows
pub(super) fn applied_windows(
    state: &ServerState,
    parser: PeriodParser<'_>,
) -> Option<BudgetWindows> {
    let router = state.shared.router.get()?;
    let catalog = router.catalog_snapshot();
    let configured = &state.config.sections.budget_windows;
    // the router's config rows keep only the params it routes on, so their budgets come from the config as startup reads them; a row the database added carries its own
    let mut deployments = configured.deployments.clone();
    deployments.extend(catalog.models.iter().map(spec_budget));
    let mut ids = config_ids(state);
    ids.extend(catalog.models.iter().map(DeploymentSpec::id));
    let section = Settings {
        provider_budget_config: configured.provider_budget_config.clone(),
        tag_budget_config: configured.tag_budget_config.clone(),
        deployments,
    };
    // the list names the check, so the limiter is built even when no budget exists yet
    read_windows(&section, &ids, parser, false)
}
