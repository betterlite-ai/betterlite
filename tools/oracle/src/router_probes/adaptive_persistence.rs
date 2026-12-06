use tokio::runtime::Builder;

use crate::router_probes::ProbeOutput;
use crate::router_probes::error::OperationError;
use crate::router_probes::random::InjectedRandom;

mod fake;
mod scenario;
mod wire;

pub use self::wire::{Input, Output};

pub(crate) fn run(
    input: &Input,
    _random: &mut InjectedRandom<'_>,
) -> Result<ProbeOutput, OperationError> {
    // a paused clock lets the 10-second flusher tick without a real wait
    let runtime = Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .map_err(|error| OperationError::InvalidRequest {
            message: error.to_string(),
        })?;
    let output = runtime.block_on(scenario::scenario(input))?;
    Ok(ProbeOutput::AdaptivePersistence(output))
}
