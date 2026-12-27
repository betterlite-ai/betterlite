use std::sync::Arc;

use betterlite_sdk::router_batch_calls::RouterBatchCalls;
use betterlite_sdk::router_call_contract::GenericCallExecutor;

use super::batch_calls::batch_calls;
use super::error::RouterCallsError;
use super::ports::call_ports;
use super::{completion_parts, proxy_seam};
use crate::state::ServerState;

// the call type B8353's cancel walk looks its executor up by
const CANCEL: &str = "acancel_batch";

// Router.acancel_batch over the cancel route's own provider call, as batch_create and batch_retrieve take theirs
pub fn batch_cancel(
    state: &Arc<ServerState>,
    executor: Arc<dyn GenericCallExecutor>,
) -> Result<RouterBatchCalls, RouterCallsError> {
    let completion = completion_parts(state)?.completion;
    let seam = proxy_seam(state)?;
    let ports = call_ports(state, &seam, &completion)?;
    batch_calls(
        state,
        &seam,
        ports.generic,
        vec![(CANCEL.to_owned(), executor)],
    )
}
