use crate::management::{
    budget_list::{self, BudgetListState},
    member_actions, spend_facets,
};
use crate::state::ServerState;
use axum::{Router, extract::DefaultBodyLimit};
use std::sync::Arc;

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    budget_list::router(BudgetListState::for_server(state))
        .merge(spend_facets::routes(state))
        .merge(member_actions::routes(state))
        .layer(DefaultBodyLimit::max(0x0010_0000))
}
