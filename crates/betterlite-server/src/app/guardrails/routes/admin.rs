use std::sync::Arc;

use axum::Router;
use axum::middleware::map_response;
use betterlite_guardrails::guardrail_registry::postgres_rows::DatabaseGuardrailRows;
use betterlite_server_guardrails::guardrails::admin_mutations::{
    self, MutationDatabase, MutationState,
};
use betterlite_server_guardrails::guardrails::admin_reads::{self, state::ReadState};

use super::GuardrailRouteState;
use super::config::FileGuardrails;
use super::database::Database;
use super::validation::public_errors;
use crate::state::ServerState;

pub(super) fn reads(state: &ServerState, routes: &GuardrailRouteState) -> Router {
    let config = FileGuardrails::load(&state.config.document, &state.shared.environment);
    admin_reads::routes(ReadState {
        runtime: Arc::clone(&routes.runtime),
        database: routes.mutation.database.is_some(),
        config: Arc::new(config),
        teams: Arc::clone(&routes.teams),
        environment: Arc::new(state.shared.environment.clone()),
    })
}

pub(super) fn writes(mutation: &MutationState<DatabaseGuardrailRows, Database>) -> Router {
    let database = mutation.database.as_ref().map(|db| MutationDatabase {
        runtime: Arc::clone(&db.runtime),
        review_rows: Arc::clone(&db.review_rows),
    });
    admin_mutations::routes(MutationState { database }).route_layer(map_response(public_errors))
}
