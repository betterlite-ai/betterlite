use betterlite_server_management::member_router_writes::fixtures::scenario::input::Scenario;
use betterlite_server_management::member_router_writes::fixtures::scenario::outcome::Outcome;
use betterlite_server_management::member_router_writes::fixtures::scenario::run::run_scenario;
use serde::{Deserialize, Serialize};
use tokio::runtime::Builder;

use crate::router_probes::ProbeOutput;
use crate::router_probes::error::OperationError;
use crate::router_probes::random::InjectedRandom;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Input(Box<Scenario>);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Output(Box<Outcome>);

pub(crate) fn run(
    input: &Input,
    _random: &mut InjectedRandom<'_>,
) -> Result<ProbeOutput, OperationError> {
    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| OperationError::InvalidRequest {
            message: error.to_string(),
        })?;
    let outcome = runtime
        .block_on(Box::pin(run_scenario(&input.0)))
        .map_err(|error| OperationError::InvalidRequest {
            message: error.to_string(),
        })?;
    Ok(ProbeOutput::MemberRouterWrites(Output(Box::new(outcome))))
}
