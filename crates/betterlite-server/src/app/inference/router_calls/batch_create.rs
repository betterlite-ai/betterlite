mod tests;

use std::sync::Arc;

use betterlite_sdk::router_batch_create::RouterBatchCreate;
use betterlite_sdk::router_call_contract::GenericCallExecutor;

use super::error::RouterCallsError;
use super::ports::call_ports;
use super::{completion_parts, proxy_seam};
use crate::state::ServerState;

pub fn batch_create(
    state: &Arc<ServerState>,
    executor: Arc<dyn GenericCallExecutor>,
) -> Result<RouterBatchCreate, RouterCallsError> {
    let completion = completion_parts(state)?.completion;
    let ports = call_ports(state, &proxy_seam(state)?, &completion)?;
    Ok(RouterBatchCreate::new(ports.generic, executor))
}
