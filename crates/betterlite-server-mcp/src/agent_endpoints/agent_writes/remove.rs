use axum::Json;
use axum::extract::{Path, Request, State};
use axum::response::{IntoResponse as _, Response};
use serde::Serialize;

use super::AgentWriteState;
use super::AgentWriteStore;
use super::ProxyUrls;
use super::error::AgentWriteError;
use super::error::write_failure;
use super::registry::AgentWriteRegistry;
use super::state::route_call;
use crate::agent_endpoints::agent_reads::AgentReads;
use crate::agent_endpoints::agent_reads::features::AgentFeatureGate;

const NO_DATABASE: &str = "Prisma client not initialized";
const LOG_PREFIX: &str = "Error deleting agent";

#[derive(Serialize)]
struct DeleteMessage {
    message: String,
}

pub async fn delete_agent<Store, Reads, Urls, Registry, Features>(
    State(state): State<AgentWriteState<Store, Reads, Urls, Registry, Features>>,
    Path(agent_id): Path<String>,
    request: Request,
) -> Response
where
    Store: AgentWriteStore,
    Reads: AgentReads,
    Urls: ProxyUrls,
    Registry: AgentWriteRegistry,
    Features: AgentFeatureGate,
{
    if let Err(response) = route_call(&state, request, NO_DATABASE).await {
        return response;
    }
    let existing = match state.reads.agent_row(&agent_id).await {
        Ok(existing) => existing,
        Err(error) => return write_failure(AgentWriteError::Read(error), LOG_PREFIX),
    };
    let Some(existing) = existing else {
        return AgentWriteError::NotFound {
            detail: format!("Agent with ID {agent_id} not found in DB."),
        }
        .into_response();
    };
    if let Err(error) = state.store.delete_agent(&agent_id).await {
        return write_failure(AgentWriteError::Persistence(error), LOG_PREFIX);
    }
    state.registry.deregister_agent(&existing.agent_name);
    Json(DeleteMessage {
        message: format!("Agent {agent_id} deleted successfully"),
    })
    .into_response()
}

mod tests;
