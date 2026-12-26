mod admin;
mod config;
pub mod database;
mod live;
mod state;
mod tests;
pub(crate) mod validation;

use std::sync::Arc;

use axum::Router;
use betterlite_guardrails::guardrail_registry::postgres_rows::DatabaseGuardrailRows;
use betterlite_guardrails::guardrail_startup::runtime::GuardrailRuntime;
use betterlite_server_base::registry_read_through::RegistryReadThrough;
use betterlite_server_guardrails::guardrail_ports::read_through::RuntimeGuardrailResync;
use betterlite_server_guardrails::guardrails::admin_mutations::MutationState;
use betterlite_server_guardrails::guardrails::admin_reads::state::UserTeams;

use self::database::{Database, PolicyPersistence};
use crate::shared_ports::agents::ProxyDbObjects;
use crate::state::ServerState;

// Both list paths are already in the management route table.
pub(crate) const ADMIN_PATHS: [&str; 7] = [
    "/guardrails",
    "/guardrails/{guardrail_id}",
    "/guardrails/{guardrail_id}/info",
    "/guardrails/ui/add_guardrail_settings",
    "/guardrails/ui/provider_specific_params",
    "/guardrails/submissions/{guardrail_id}/approve",
    "/guardrails/submissions/{guardrail_id}/reject",
];

type ReadThrough =
    RegistryReadThrough<RuntimeGuardrailResync<DatabaseGuardrailRows, ProxyDbObjects>>;

pub struct GuardrailRouteState {
    pub runtime: Arc<GuardrailRuntime<DatabaseGuardrailRows>>,
    pub mutation: MutationState<DatabaseGuardrailRows, Database>,
    pub read_through: Arc<ReadThrough>,
    pub policies: Option<Arc<PolicyPersistence>>,
    pub teams: Arc<dyn UserTeams>,
}

pub(super) fn mount_admin(
    router: Router,
    state: &Arc<ServerState>,
    guardrails: &GuardrailRouteState,
) -> Router {
    let reads = admin::reads(state, guardrails);
    let writes = admin::writes(&guardrails.mutation);
    router.merge(reads).merge(writes)
}
