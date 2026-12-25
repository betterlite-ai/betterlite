use std::sync::{Arc, Mutex};

use axum::Router;
use betterlite_config::loader::startup::process_environment;
use betterlite_db::tool_policy_store::registry::ToolPolicyRegistry;
use betterlite_server_ops::tool_policy_routes::routes::routes as mount_tool_policy;
use betterlite_server_ops::tool_policy_routes::state::{STATEMENT_DEADLINE, ToolPolicyState};
use chrono::Utc;

use crate::app::spend::cli_writer_store;
use crate::spend::runtime::canceller::statement_canceller;
use crate::state::ServerState;

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let environment = process_environment();
    let canceller = statement_canceller(&state.config, &environment, &state.shared.secrets);
    mount_tool_policy(ToolPolicyState {
        store: cli_writer_store(state),
        reconnect: state.shared.db_reconnect.as_ref().map(Arc::clone),
        registry: Arc::new(Mutex::new(ToolPolicyRegistry::default())),
        canceller,
        deadline: STATEMENT_DEADLINE,
        now: Utc::now,
    })
}

mod tests;
