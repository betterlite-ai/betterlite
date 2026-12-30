use std::sync::Arc;

use axum::Json;
use axum::response::{IntoResponse as _, Response};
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
    let agent = match known_agent(state, database, agent_id).await {
        Ok(found) => found,
        Err(missing) => return missing.into_response(),
    };
    // the writer checks and extends the list it saves, and publishes it once saved
    let append = GroupAppend {
        known_ids: state.registry.ids_for_agent(&agent.agent_id),
        agent_id: agent.agent_id,
    };
    let appended = state
        .config
        .append_public_group(append, Arc::clone(&state.public_groups))
        .await;
    match appended {
        Ok(Some(updated)) => make_public_response(updated, caller),
        Ok(None) => already_public(&agent.agent_name).into_response(),
        Err(error) => save_failure(error),
    }
}

// make_agents_public: check every supplied id exists, then save the whole list
pub(super) async fn make_bulk(
    state: &AgentAdminState,
    rows: &dyn AgentRowLookup,
    agent_ids: &[String],
    admin: &AdminCaller,
) -> Response {
    for agent_id in agent_ids {
        if let Err(missing) = known_agent(state, rows, agent_id).await {
            return missing.into_response();
        }
    }
    let running = Arc::clone(&state.public_groups);
    let saving = state.config.save_public_groups(agent_ids.to_vec(), running);
    let saved = saving.await;
    saved.map_or_else(save_failure, |groups| make_public_response(groups, admin))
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

fn make_public_response(groups: Vec<String>, caller: &AdminCaller) -> Response {
    Json(AgentMakePublicResponse {
        message: String::from(SUCCESS_MESSAGE),
        public_agent_groups: groups,
        // LiteLLM declares updated_by as a str, so a caller with no user_id gets an empty one instead of a 500
        updated_by: caller.user_id.clone().unwrap_or_default(),
    })
    .into_response()
}
