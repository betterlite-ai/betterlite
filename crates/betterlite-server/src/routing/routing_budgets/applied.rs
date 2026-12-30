use std::sync::{Arc, PoisonError};

use betterlite_config::sections::budget_windows::{DeploymentBudgetConfig, Settings};
use betterlite_models::decisions::Json;
use betterlite_router::budget_windows::service::BudgetWindows;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use rust_decimal::Decimal;
use tokio::runtime::Handle;

use super::logger::register_budget_logger;
use super::{config_ids, fill, period_inputs, read_windows};
use crate::routing::budget_windows::PeriodParser;
use crate::routing::routing_value_store::wall_clock;
use crate::state::ServerState;

// set_optional_pre_call_checks builds RouterBudgetLimiting over the router's model_list of that moment, on the server's tracker since the router read is sync
pub(crate) fn install_applied(
    state: &Arc<ServerState>,
    catalog: Arc<DeploymentCatalog>,
    runtime: &Handle,
) {
    if !state.routing_budgets.begin() {
        return;
    }
    let tasks = state
        .audit_sink
        .parts
        .tasks
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let server = Arc::clone(state);
    let tracker = tasks.clone();
    let install = async move {
        let Some(windows) = applied_windows(&server, &catalog) else {
            server.routing_budgets.finish(None);
            return;
        };
        fill(&server, &tracker, windows, wall_clock()).await;
        // the new limiter joins the live litellm.callbacks so its success hook counts spend; the registry keeps one entry when two lists race
        let mut registry = server
            .shared
            .callbacks
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        register_budget_logger(&server, &mut registry);
    };
    let _install = tasks.spawn_on(install, runtime);
}

// RouterBudgetLimiting(provider_budget_config=self.provider_budget_config, model_list=self.model_list): the config's provider and tag budgets, and the deployment budgets of the router's rows
fn applied_windows(state: &ServerState, catalog: &DeploymentCatalog) -> Option<BudgetWindows> {
    let configured = &state.config.sections.budget_windows;
    // the router's config rows keep only the params it routes on, so their budgets come from the config as startup reads them; a row the database added carries its own
    let mut deployments = configured.deployments.clone();
    deployments.extend(catalog.models.iter().map(deployment_budget));
    let mut ids = config_ids(state);
    ids.extend(catalog.models.iter().map(DeploymentSpec::id));
    let section = Settings {
        provider_budget_config: configured.provider_budget_config.clone(),
        tag_budget_config: configured.tag_budget_config.clone(),
        deployments,
    };
    let (now, database) = period_inputs(state);
    let parser = PeriodParser {
        now,
        timezone: None,
        database: &database,
    };
    // the list names the check, so the limiter is built even when no budget exists yet
    read_windows(&section, &ids, parser, false)
}

// _init_deployment_budgets reads max_budget and budget_duration from each deployment's litellm_params
pub(super) fn deployment_budget(spec: &DeploymentSpec) -> DeploymentBudgetConfig {
    let params = &spec.litellm_params;
    DeploymentBudgetConfig {
        max_budget: params.get("max_budget").and_then(money),
        budget_duration: params.get("budget_duration").and_then(duration),
    }
}

// GenericBudgetInfo coerces budget_limit to a float, so a number and a numeric string both count
fn money(value: &Json) -> Option<Decimal> {
    match value {
        Json::Number(number) => number.to_string().parse().ok(),
        Json::Text(amount) => amount.parse().ok(),
        Json::Null | Json::Bool(_) | Json::List(_) | Json::Object(_) => None,
    }
}

fn duration(value: &Json) -> Option<String> {
    match value {
        Json::Text(period) => Some(period.clone()),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => None,
    }
}
