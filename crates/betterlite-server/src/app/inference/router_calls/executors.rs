use std::sync::Arc;
use std::time::{Instant, SystemTime};

use betterlite_bedrock::passthrough::sdk_call::BedrockSdkCall;
use betterlite_core::api::passthrough_call::aws::AwsPassthrough;
use betterlite_core::api::passthrough_call::ports::PassthroughPorts;
use betterlite_logging::logging_state::correlation::CorrelationSettings;
use betterlite_sdk::call_wrapper::ports::WrapperClock;
use betterlite_sdk::router_passthrough::{PassthroughRuntime, passthrough_executors};
use betterlite_server_ops::policy_catalog_routes::sdk::ports::Runtime as SdkRuntime;
use betterlite_streaming::collected_assembly::counter::CollectedCounter;

use super::CallExecutors;
use super::error::RouterCallsError;
use crate::state::ServerState;
use crate::state::logging_wiring::Slot;

// B10166's AWS port over the process environment and the shared credential chain, and B10186's bundled counter beside it
pub(crate) fn passthrough_ports(state: &ServerState) -> Result<PassthroughPorts, RouterCallsError> {
    let shared = &state.shared;
    let bedrock = BedrockSdkCall::from_environment(
        &shared.environment,
        shared.aws_credentials.clone(),
        SystemTime::now,
    )
    .map_err(RouterCallsError::AwsSettings)?;
    let aws: Arc<dyn AwsPassthrough> = Arc::new(bedrock);
    let counter = CollectedCounter::bundled().ok_or(RouterCallsError::Vocabulary)?;
    Ok(PassthroughPorts { aws, counter })
}

// B8691's passthrough executors over the server's client, AWS chain and logging pipeline: allm_passthrough_route and llm_passthrough_route.
pub(super) fn passthrough(state: &Arc<ServerState>) -> Result<CallExecutors, RouterCallsError> {
    let shared = &state.shared;
    let ports = passthrough_ports(state)?;
    let wiring =
        Slot::wiring(state).map_err(|source| RouterCallsError::Logging(Box::new(source)))?;
    let runtime = Arc::new(SdkRuntime {
        start: Instant::now(),
    });
    let runtime_clock = Arc::clone(&runtime);
    let clock: Arc<dyn WrapperClock> = runtime_clock;
    Ok(passthrough_executors(
        shared.client.clone(),
        shared.environment.clone(),
        ports,
        Some(Arc::clone(&wiring.success)),
        PassthroughRuntime {
            correlation: CorrelationSettings::default(),
            clock,
            ids: runtime,
        },
    ))
}
