mod category;
mod rows;
mod runner;
mod tests;

use std::path::PathBuf;
use std::sync::Arc;

use axum::Router;
use axum::middleware::map_response;
use betterlite_config::sections::content_filter_catalog::roots::data_roots;
use betterlite_guardrails::guardrail_registry::postgres_rows::DatabaseGuardrailRows;
use betterlite_server_guardrails::guardrail_ports::read_through::{
    RuntimeGuardrailLookup, RuntimeGuardrailResync,
};
use betterlite_server_guardrails::guardrails::catalog_apply::ports::{
    ApplyPorts, NoHooks, NoSpans,
};
use betterlite_server_guardrails::guardrails::catalog_apply::{self, CatalogApplyState};
use betterlite_server_guardrails::guardrails::custom_code_test::route::{
    SandboxedCode, routes as custom_code_routes,
};
use betterlite_server_guardrails::guardrails::custom_code_test::run::EXECUTION_TIMEOUT;
use betterlite_server_guardrails::guardrails::submissions::route::routes as submission_routes;
use betterlite_server_guardrails::guardrails::submissions::{SubmissionsState, SystemClock};

use self::runner::HeldClasses;
use super::routes::GuardrailRouteState;
use super::routes::database::Database;
use super::routes::validation::public_errors;
use crate::shared_ports::agents::ProxyDbObjects;
use crate::state::ServerState;

// The other paths of these routes already match a route table or the ADMIN_PATHS templates.
pub(crate) const PATHS: [&str; 3] = [
    "/apply_guardrail",
    "/guardrails/ui/major_airlines",
    category::PATH,
];

type Catalog = CatalogApplyState<
    RuntimeGuardrailLookup<DatabaseGuardrailRows>,
    RuntimeGuardrailResync<DatabaseGuardrailRows, ProxyDbObjects>,
>;

struct States {
    submissions: SubmissionsState<Database>,
    catalog: Catalog,
    sandbox: SandboxedCode,
}

fn states(state: &ServerState, routes: &GuardrailRouteState) -> States {
    let shared = &state.shared;
    let submissions = SubmissionsState {
        database: routes
            .mutation
            .database
            .as_ref()
            .map(|database| Arc::clone(&database.review_rows)),
        users: Arc::clone(&routes.teams),
        clock: Arc::new(SystemClock),
    };
    let ports = ApplyPorts {
        runner: Arc::new(HeldClasses(Arc::clone(&shared.guardrails.classes))),
        hooks: Arc::new(NoHooks),
        sink: Arc::new(NoSpans),
    };
    let catalog = CatalogApplyState {
        ports: Arc::new(ports),
        lookup: Arc::new(RuntimeGuardrailLookup {
            runtime: Arc::clone(&routes.runtime),
        }),
        read_through: Arc::clone(&routes.read_through),
        roots: content_roots(),
        tasks: state.auth_key_lookup.tasks.clone(),
    };
    let sandbox = SandboxedCode {
        host: Arc::clone(&shared.guardrails.classes.custom_code().sandbox),
        timeout: EXECUTION_TIMEOUT,
    };
    States {
        submissions,
        catalog,
        sandbox,
    }
}

// LiteLLM's content_filter_data_roots; without the installed files every category answers its 404
fn content_roots() -> Arc<[PathBuf]> {
    match data_roots() {
        Ok(found) => Arc::<[PathBuf]>::from(found),
        Err(error) => {
            tracing::error!(%error, "the guardrail category files are not installed");
            Arc::<[PathBuf]>::from(Vec::new())
        }
    }
}

pub fn mount(router: Router, state: &Arc<ServerState>, guardrails: &GuardrailRouteState) -> Router {
    let built = states(state, guardrails);
    let submissions = submission_routes(built.submissions).route_layer(map_response(public_errors));
    let catalog =
        catalog_apply::routes(built.catalog).route_layer(map_response(category::download));
    router
        .merge(submissions)
        .merge(catalog)
        .merge(custom_code_routes(Arc::new(built.sandbox)))
}
