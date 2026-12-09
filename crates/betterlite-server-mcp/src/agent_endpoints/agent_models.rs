mod tests;

use std::sync::Arc;

use betterlite_auth::agent_access_groups::access::AgentAccess;
use betterlite_auth::agent_policy::AgentResponse as PolicyAgent;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_management::model_management::group_info::ModelGroupInfoProxy;
use chrono::{DateTime, SecondsFormat, Utc};

use crate::agent_endpoints::agent_reads::access::{AgentAccessPolicy, AgentRegistryAccess};
use crate::agent_endpoints::agent_reads::convert::core_agent;

pub const AGENT_PROVIDER: &str = "a2a";

// The two services B060's and B850's handlers read to append agent rows; B8647 mounts it once as an axum Extension so both handlers answer the same way the agents routes do.
#[derive(Clone)]
pub struct AgentModelRows {
    pub access: Arc<dyn AgentAccessPolicy>,
    pub registry: Arc<dyn AgentRegistryAccess>,
}

// One /model_group/info row for an agent: the three declared fields, everything else the defaults.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentModelGroup {
    pub model_group: String,
    pub mode: String,
    pub providers: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentModelLitellmParams {
    pub model: String,
    pub custom_llm_provider: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentModelInfoDetails {
    pub id: String,
    pub mode: String,
    pub db_model: bool,
    pub created_by: Option<String>,
    pub created_at: Option<DateTime<Utc>>,
    pub updated_at: Option<DateTime<Utc>>,
}

// One /v2/model/info row for an agent, in LiteLLM's append_agents_to_model_info shape.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentModelInfo {
    pub model_name: String,
    pub litellm_params: AgentModelLitellmParams,
    pub model_info: AgentModelInfoDetails,
}

// LiteLLM's default ModelGroupInfoProxy construction for an agent, with providers ["a2a"].
pub fn group_row(group: AgentModelGroup) -> ModelGroupInfoProxy {
    let mut row = ModelGroupInfoProxy::row(None, &group.model_group, false);
    row.mode = Some(group.mode);
    row.providers = group.providers;
    row
}

// The JSON object /v2/model/info appends, with the keys in LiteLLM's insertion order.
pub fn json_row(info: AgentModelInfo) -> JsonObject {
    let mut params = JsonObject::new();
    params.insert(String::from("model"), Json::Text(info.litellm_params.model));
    params.insert(
        String::from("custom_llm_provider"),
        Json::Text(info.litellm_params.custom_llm_provider),
    );
    let details = info.model_info;
    let mut model_info = JsonObject::new();
    model_info.insert(String::from("id"), Json::Text(details.id));
    model_info.insert(String::from("mode"), Json::Text(details.mode));
    model_info.insert(String::from("db_model"), Json::Bool(details.db_model));
    model_info.insert(String::from("created_by"), text_or_null(details.created_by));
    model_info.insert(
        String::from("created_at"),
        timestamp_or_null(details.created_at),
    );
    model_info.insert(
        String::from("updated_at"),
        timestamp_or_null(details.updated_at),
    );
    let mut row = JsonObject::new();
    row.insert(String::from("model_name"), Json::Text(info.model_name));
    row.insert(String::from("litellm_params"), Json::Object(params));
    row.insert(String::from("model_info"), Json::Object(model_info));
    row
}

fn text_or_null(value: Option<String>) -> Json {
    match value {
        Some(text) => Json::Text(text),
        None => Json::Null,
    }
}

// B4770's AgentResponse serializes a timestamp the way chrono's serde does, RFC 3339 with Z.
fn timestamp_or_null(value: Option<DateTime<Utc>>) -> Json {
    match value {
        Some(moment) => Json::Text(moment.to_rfc3339_opts(SecondsFormat::AutoSi, true)),
        None => Json::Null,
    }
}

// LiteLLM's append_agents_to_model_group: only a Restricted caller gets rows, ids in string order, a legacy id resolving through the registry; an access failure logs debug and adds nothing.
pub async fn agent_model_groups(
    access: &dyn AgentAccessPolicy,
    registry: &dyn AgentRegistryAccess,
    caller: &UserAPIKeyAuth,
) -> Vec<AgentModelGroup> {
    model_rows(access, registry, caller, "model_group/info", group_for).await
}

// LiteLLM's append_agents_to_model_info: the same walk, with the model_info row each agent exposes.
pub async fn agent_model_infos(
    access: &dyn AgentAccessPolicy,
    registry: &dyn AgentRegistryAccess,
    caller: &UserAPIKeyAuth,
) -> Vec<AgentModelInfo> {
    model_rows(access, registry, caller, "v2/model/info", model_info).await
}

// The Restricted caller's agents in string id order, each mapped to its row; Unrestricted or an access failure adds nothing.
async fn model_rows<T>(
    access: &dyn AgentAccessPolicy,
    registry: &dyn AgentRegistryAccess,
    caller: &UserAPIKeyAuth,
    list: &'static str,
    row: fn(&PolicyAgent) -> T,
) -> Vec<T> {
    let allowed = match access.resolved(caller).await {
        Ok(AgentAccess::Restricted(ids)) => ids,
        Ok(AgentAccess::Unrestricted) => return Vec::new(),
        Err(source) => {
            tracing::debug!("Error appending agents to {list}: {source}");
            return Vec::new();
        }
    };
    let mut rows = Vec::new();
    for agent_id in allowed {
        let Some(agent) = registry.get_agent_by_id(&agent_id) else {
            continue;
        };
        rows.push(row(&agent));
    }
    rows
}

// One /model_group/info row for the agent, named a2a/<agent_name>.
fn group_for(agent: &PolicyAgent) -> AgentModelGroup {
    AgentModelGroup {
        model_group: format!("{AGENT_PROVIDER}/{}", agent.agent_name),
        mode: String::from("chat"),
        providers: vec![String::from(AGENT_PROVIDER)],
    }
}

fn model_info(agent: &PolicyAgent) -> AgentModelInfo {
    let (created_at, updated_at) = timestamps(agent);
    let model_name = format!("{AGENT_PROVIDER}/{}", agent.agent_name);
    AgentModelInfo {
        model_name: model_name.clone(),
        litellm_params: AgentModelLitellmParams {
            model: model_name,
            custom_llm_provider: String::from(AGENT_PROVIDER),
        },
        model_info: AgentModelInfoDetails {
            id: agent.agent_id.clone(),
            mode: String::from("chat"),
            db_model: true,
            created_by: agent.created_by.clone(),
            created_at,
            updated_at,
        },
    }
}

// The registry's record is the policy shape; the typed record answers the timestamps B4770 writes.
fn timestamps(agent: &PolicyAgent) -> (Option<DateTime<Utc>>, Option<DateTime<Utc>>) {
    match core_agent(agent) {
        Ok(typed) => (typed.created_at, typed.updated_at),
        Err(_source) => (None, None),
    }
}
