use std::sync::Arc;

use axum::Json;
use axum::response::{IntoResponse, Response};
use betterlite_core::agents::AgentMakePublicResponse;

use super::AgentAdminState;
use super::caller::AdminCaller;
use super::error::{already_public, missing_agent, save_failure, unexpected_failure};
use super::ports::{AgentRowLookup, GroupAppend, KnownAgent};
use crate::agent_endpoints::identity_admin::error::IdentityAdminError;

const SUCCESS_MESSAGE: &str = "Successfully updated public agent groups";

// make_agent_public: append the found agent's id, save the config, then publish the list public discovery reads
pub(super) async fn make_single(
    state: &AgentAdminState,
    database: &dyn AgentRowLookup,
    agent_id: &str,
    caller: &AdminCaller,
) -> Response {
    match appended_groups(state, database, agent_id).await {
        Ok(updated) => Json(make_public_response(updated, caller)).into_response(),
        Err(refused) => refused,
    }
}

// the writer checks and extends the list it saves, and publishes it once saved
async fn appended_groups(
    state: &AgentAdminState,
    database: &dyn AgentRowLookup,
    agent_id: &str,
) -> Result<Vec<String>, Response> {
    let agent = known_agent(state, database, agent_id)
        .await
        .map_err(IntoResponse::into_response)?;
    let append = GroupAppend {
        known_ids: state.registry.ids_for_agent(&agent.agent_id),
        agent_id: agent.agent_id,
    };
    let appended = state
        .config
        .append_public_group(append, Arc::clone(&state.public_groups))
        .await;
    match appended {
        Ok(Some(updated)) => Ok(updated),
        Ok(None) => Err(already_public(&agent.agent_name).into_response()),
        Err(error) => Err(save_failure(error)),
    }
}

// make_agents_public: check every supplied id exists, then replace the list in memory before saving the config
pub(super) async fn make_bulk(
    state: &AgentAdminState,
    database: &dyn AgentRowLookup,
    agent_ids: &[String],
    caller: &AdminCaller,
) -> Response {
    if let Some(error) = missing_listed_agent(state, database, agent_ids).await {
        return error.into_response();
    }
    let groups = agent_ids.to_vec();
    if let Err(error) = state
        .config
        .save_public_groups(&groups, Arc::clone(&state.public_groups))
        .await
    {
        return save_failure(error);
    }
    Json(make_public_response(groups, caller)).into_response()
}

// AGENT_REGISTRY.get_agent_by_id first, then the row the agents table holds for an id the registry does not know
async fn known_agent(
    state: &AgentAdminState,
    database: &dyn AgentRowLookup,
    agent_id: &str,
) -> Result<KnownAgent, IdentityAdminError> {
    if let Some(agent) = state.registry.agent_by_id(agent_id) {
        return Ok(agent);
    }
    database
        .agent_row(agent_id)
        .await
        .map_err(unexpected_failure)?
        .ok_or_else(|| missing_agent(agent_id))
}

async fn missing_listed_agent(
    state: &AgentAdminState,
    database: &dyn AgentRowLookup,
    agent_ids: &[String],
) -> Option<IdentityAdminError> {
    for agent_id in agent_ids {
        if let Err(error) = known_agent(state, database, agent_id).await {
            return Some(error);
        }
    }
    None
}

fn make_public_response(groups: Vec<String>, caller: &AdminCaller) -> AgentMakePublicResponse {
    AgentMakePublicResponse {
        message: String::from(SUCCESS_MESSAGE),
        public_agent_groups: groups,
        // LiteLLM declares updated_by as a str, so a caller with no user_id gets an empty one instead of a 500
        updated_by: caller.user_id.clone().unwrap_or_default(),
    }
}
