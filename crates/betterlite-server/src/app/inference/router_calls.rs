mod assistants;
pub mod batch_create;
pub mod batch_retrieve;
pub mod decisions;
pub mod embedder;
pub mod error;
mod executors;
mod ports;
pub(crate) mod stream_facts;
mod tests;
mod vector;

use self::assistants::AssistantAdapter;
use betterlite_router_ports::call_ports::call_types::vector::VectorAdapter;
use betterlite_router_ports::call_ports::call_types::{Owners, call_types};
use betterlite_router_ports::router_source::RouterSource;
use betterlite_sdk::router_call_types::RouterCallTypes;
use std::sync::Arc;

use betterlite_sdk::router_call_contract::GenericCallExecutor;
use betterlite_sdk::router_completion::RouterCompletion;
use betterlite_sdk::router_generic::RouterGeneric;
use betterlite_sdk::router_single_calls::RouterSingleCalls;

use self::decisions::executors::decisions_executors;
use self::decisions::{ServerDecisions, server_decisions};
use self::error::RouterCallsError;
use self::executors::passthrough;
use self::ports::call_ports;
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
    // the call without a router; the adecisions and asystemone executors hold this same instance
    pub decisions: Arc<ServerDecisions>,
    pub generic: Arc<RouterGeneric>,
    pub call_types: Arc<RouterCallTypes>,
    pub single: Arc<RouterSingleCalls>,
}

pub fn router_calls(state: &Arc<ServerState>) -> Result<RouterCalls, RouterCallsError> {
    let genai =
        GoogleSdkCall::new(state, &state.shared.environment).map_err(RouterCallsError::Genai)?;
    let mut executors = genai_executors(&Arc::new(genai));
    executors.extend(passthrough(state)?);
    let completion = completion_parts(state)?;
    assemble(state, completion, executors)
}

fn assemble(
    state: &Arc<ServerState>,
    completion: RouterCompletion,
    executors: CallExecutors,
) -> Result<RouterCalls, RouterCallsError> {
    let ports = call_ports(state, &completion)?;
    // built once: RouterCalls hands the client out, and its two executors lead the call type list
    let decisions = Arc::new(server_decisions(state).map_err(RouterCallsError::Decisions)?);
    let mut listed = decisions_executors(&decisions);
    listed.extend(executors);
    let router = RouterGeneric::new(ports.generic.clone(), listed.clone())
        .map_err(RouterCallsError::Executors)?;
    let single_calls = RouterSingleCalls::new(
        completion.clone(),
        ports.blocking,
        ports.checks,
        listed.clone(),
    )
    .map_err(RouterCallsError::Executors)?;
    let single = Arc::new(single_calls);
    let generic = Arc::new(router);
    let handle = Arc::clone(&state.shared.router);
    let source: Arc<dyn RouterSource> = handle;
    let weak = Arc::downgrade(state);
    let owners = Owners {
        fallbacks: ports.fallbacks,
        assistants: Arc::new(AssistantAdapter(Arc::downgrade(state))),
        embeddings: Arc::new(VectorAdapter {
            source: Arc::clone(&source),
            single: Arc::clone(&single),
            direct: Arc::new(move || vector::direct(&weak)),
        }),
    };
    let engine = Arc::clone(&generic);
    let table = call_types(source, engine, &ports.generic, listed, owners)
        .map_err(RouterCallsError::Executors)?;
    Ok(RouterCalls {
        call_types: table,
        completion: Arc::new(completion),
        decisions,
        generic,
        single,
    })
}
