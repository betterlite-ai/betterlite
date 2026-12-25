use std::sync::{Arc, PoisonError};

use indexmap::IndexMap;
use tokio::runtime::Handle;

use super::later::install_later;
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
