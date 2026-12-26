mod scope;
mod tests;
mod versions;

use std::sync::Arc;

use axum::Router;
use betterlite_db::policy_versions::PolicyVersions;
use betterlite_guardrails::guardrail_registry::postgres_rows::DatabaseGuardrailRows;
use betterlite_policy::validation::PolicyValidator;
use betterlite_server_ops::policy_crud_routes::PolicyCrudState;
use betterlite_server_ops::policy_crud_routes::routes::routes as crud_routes;
use betterlite_server_ops::policy_runtime::validator::LiveGuardrails;
use betterlite_server_ops::policy_version_routes::routes::{
    PolicyVersionRoutesState, routes as version_routes,
};
use chrono::Utc;

use self::scope::{Aliases, Models};
use self::versions::VersionClient;
use super::routes::GuardrailRouteState;
use super::routes::database::PolicyPersistence;
use crate::state::ServerState;

// The management route table already admits /policies/attachments/list.
pub(crate) const PATHS: [&str; 10] = [
    "/policies",
    "/policies/list",
    "/policies/{policy_id}",
    "/policies/{policy_id}/resolved-guardrails",
    "/policies/attachments",
    "/policies/attachments/{attachment_id}",
    "/policies/name/{policy_name}/versions",
    "/policies/{policy_id}/status",
    "/policies/compare",
    "/policies/name/{policy_name}/all-versions",
];

type Crud =
    PolicyCrudState<PolicyPersistence, LiveGuardrails<DatabaseGuardrailRows>, Aliases, Models>;

fn states(
    state: &ServerState,
    routes: &GuardrailRouteState,
) -> (Crud, Option<PolicyVersions<VersionClient>>) {
    let shared = &state.shared;
    let database = routes.policies.as_ref();
    let validator = PolicyValidator {
        guardrails: LiveGuardrails {
            runtime: Arc::clone(&routes.runtime),
        },
        database: database.map(|handle| Aliases(Arc::clone(&handle.client.stores.writer))),
        router: Some(Models(Arc::clone(&shared.router))),
    };
    let crud = PolicyCrudState {
        database: database.map(Arc::clone),
        policies: Arc::clone(&shared.policy_registry),
        attachments: Arc::clone(&shared.attachment_registry),
        validator,
        now: Utc::now,
    };
    let versions = database.map(|handle| PolicyVersions {
        client: VersionClient(Arc::clone(handle)),
        registry: Arc::clone(&handle.registry),
        now: Utc::now,
    });
    (crud, versions)
}

pub fn mount(router: Router, state: &Arc<ServerState>, guardrails: &GuardrailRouteState) -> Router {
    let (crud, versions) = states(state, guardrails);
    router
        .merge(crud_routes(crud))
        .merge(version_routes(PolicyVersionRoutesState::new(versions)))
}
