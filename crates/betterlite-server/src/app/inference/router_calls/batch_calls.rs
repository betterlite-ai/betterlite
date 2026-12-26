use std::sync::Arc;

use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::batch_records::BatchRecords;
use betterlite_router_ports::call_ports::batch_calls::{
    BatchCredentialsAdapter, LlmProviderAdapter,
};
use betterlite_router_ports::router_source::RouterSource;
use betterlite_sdk::router_batch_calls::{BatchCallPorts, RouterBatchCalls};
use betterlite_sdk::router_generic::RouterGenericParts;

use super::CallExecutors;
use super::batch_retrieve::batch_lists;
use super::error::RouterCallsError;
use crate::app::inference::router_completion::RouterSeam;
use crate::state::ServerState;
use crate::state::request_setup::snapshot;

// B8353's batch, file and vector store create calls over the single calls' parts and executors; a cancel reads the server's credential list as it is at each call.
pub(super) fn batch_calls(
    state: &ServerState,
    seam: &RouterSeam<'_>,
    generic: RouterGenericParts,
    executors: CallExecutors,
) -> Result<RouterBatchCalls, RouterCallsError> {
    let lists = batch_lists(state, seam)?;
    let handle = Arc::clone(&seam.router);
    let source: Arc<dyn RouterSource> = handle;
    let registry = Arc::clone(&state.shared.credentials);
    let credentials = BatchCredentialsAdapter {
        source: Arc::clone(&source),
        credentials: Arc::new(move || snapshot(&registry.credential_list())),
    };
    let ports = BatchCallPorts {
        models: lists.models,
        healthy: lists.healthy,
        credentials: Arc::new(credentials),
        llm_providers: Arc::new(LlmProviderAdapter { source }),
        records: BatchRecords {
            limits: ApiLimits::default(),
        },
    };
    RouterBatchCalls::new(generic, ports, executors).map_err(RouterCallsError::Executors)
}
