pub mod batch_create;
pub mod batch_retrieve;
pub mod decisions;
pub mod embedder;
pub mod error;
mod executors;
mod ports;
pub(crate) mod stream_facts;
mod tests;

use std::sync::Arc;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_sdk::router_call_contract::GenericCallExecutor;
use betterlite_sdk::router_completion::RouterCompletion;
use betterlite_sdk::router_generic::RouterGeneric;
use betterlite_sdk::router_single_calls::RouterSingleCalls;

use self::decisions::executors::decisions_executors;
use self::decisions::{ServerDecisions, server_decisions};
use self::error::RouterCallsError;
use self::executors::passthrough;
use self::ports::call_ports;
use crate::api::agents::collection_routes::processing::AgentRequestProcessing;
use crate::app::inference::google_agents::GoogleAgents;
use crate::app::inference::google_sdk_call::GoogleSdkCall;
use crate::app::inference::google_sdk_call::executors::genai_executors;
// The batch builders also need the settings and counters kept alongside the shared parts.
use crate::app::inference::router_completion::router_completion as completion_parts;
use crate::state::ServerState;

// The call types a generic or single call can name, in lookup order; the container and video executors go in front when they land.
type CallExecutors = Vec<(String, Arc<dyn GenericCallExecutor>)>;

// The router's calls every route reaches: chat and completion, the generic call types with their fallbacks, and the single calls beside chat.
pub struct RouterCalls {
    pub completion: Arc<RouterCompletion>,
    // the managed agent routes' processing over this generic call; its TLS settings fail at startup like the other calls
    pub agents: Arc<dyn AgentRequestProcessing<UserAPIKeyAuth>>,
    // the call without a router; the adecisions and asystemone executors hold this same instance
    pub decisions: Arc<ServerDecisions>,
    // the generate content session its executors hold, which the Google routes reuse
    pub genai: Arc<GoogleSdkCall>,
    pub generic: Arc<RouterGeneric>,
    pub single: Arc<RouterSingleCalls>,
}

pub fn router_calls(state: &Arc<ServerState>) -> Result<RouterCalls, RouterCallsError> {
    let genai =
        GoogleSdkCall::new(state, &state.shared.environment).map_err(RouterCallsError::Genai)?;
    let sdk_call = Arc::new(genai);
    let mut executors = genai_executors(&sdk_call);
    executors.extend(passthrough(state)?);
    let completion = completion_parts(state)?;
    assemble(state, completion, executors, sdk_call)
}

fn assemble(
    state: &Arc<ServerState>,
    completion: RouterCompletion,
    executors: CallExecutors,
    genai: Arc<GoogleSdkCall>,
) -> Result<RouterCalls, RouterCallsError> {
    let ports = call_ports(state, &completion)?;
    // built once: RouterCalls hands the client out, and its two executors lead the call type list
    let decisions = Arc::new(server_decisions(state).map_err(RouterCallsError::Decisions)?);
    let mut listed = decisions_executors(&decisions);
    listed.extend(executors);
    let generic = Arc::new(
        RouterGeneric::new(ports.generic, listed.clone()).map_err(RouterCallsError::Executors)?,
    );
    let agents = GoogleAgents::new(state, &generic, &state.shared.environment)
        .map_err(RouterCallsError::Agents)?;
    let single = RouterSingleCalls::new(completion.clone(), ports.blocking, ports.checks, listed)
        .map_err(RouterCallsError::Executors)?;
    Ok(RouterCalls {
        completion: Arc::new(completion),
        agents: Arc::new(agents),
        decisions,
        genai,
        generic,
        single: Arc::new(single),
    })
}
