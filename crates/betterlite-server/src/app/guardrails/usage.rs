mod errors;
mod handlers;
mod logs;
mod models;
mod pages;
mod projections;
mod repository;
mod tests;

use std::sync::Arc;

use axum::{Router, routing::get};
use betterlite_guardrails::guardrail_registry::postgres_rows::DatabaseGuardrailRows;
use betterlite_guardrails::guardrail_startup::runtime::GuardrailRuntime;
use chrono::{DateTime, Utc};

use super::routes::{GuardrailRouteState, database::Database};
use crate::state::ServerState;

const DETAIL: &str = "/guardrails/usage/detail/{guardrail_id}";
const LOGS: &str = "/guardrails/usage/logs";
const POLICIES: &str = "/policies/usage/overview";
// The guardrail overview already belongs to the admin viewer route table.
pub(crate) const PATHS: [&str; 3] = [DETAIL, LOGS, POLICIES];

struct Dashboard {
    server: Arc<ServerState>,
    runtime: Arc<GuardrailRuntime<DatabaseGuardrailRows>>,
    database: Option<Arc<Database>>,
    now: fn() -> DateTime<Utc>,
}

#[derive(Clone, Copy)]
enum Scope {
    Guardrails,
    Policies,
}

pub(super) fn mount(
    router: Router,
    state: &Arc<ServerState>,
    guardrails: &GuardrailRouteState,
) -> Router {
    let dashboard = Arc::new(Dashboard {
        server: Arc::clone(state),
        runtime: Arc::clone(&guardrails.runtime),
        database: guardrails
            .mutation
            .database
            .as_ref()
            .map(|db| Arc::clone(&db.review_rows)),
        now: Utc::now,
    });
    let reads = Router::new()
        .route("/guardrails/usage/overview", get(handlers::overview))
        .route(POLICIES, get(handlers::overview))
        .route(DETAIL, get(handlers::detail))
        .route(LOGS, get(handlers::logs));
    router.merge(reads.with_state(dashboard))
}
