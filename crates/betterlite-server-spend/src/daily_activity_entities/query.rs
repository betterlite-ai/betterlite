use serde::Deserialize;

use crate::daily_activity_scopes::query::{
    EntityQuery, TeamQueryParams, UserQueryParams, split_excluded_ids, split_ids,
    team_entity_query, user_entity_query,
};

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct TagQueryParams {
    #[serde(default)]
    pub start_date: Option<String>,
    #[serde(default)]
    pub end_date: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default, rename = "api_key")]
    pub api_key_hash: Option<String>,
    #[serde(default)]
    pub tags: Option<String>,
    #[serde(default)]
    pub timezone: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct OrganizationQueryParams {
    #[serde(default)]
    pub organization_ids: Option<String>,
    #[serde(default)]
    pub start_date: Option<String>,
    #[serde(default)]
    pub end_date: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default, rename = "api_key")]
    pub api_key_hash: Option<String>,
    #[serde(default)]
    pub exclude_organization_ids: Option<String>,
    #[serde(default)]
    pub timezone: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct CustomerQueryParams {
    #[serde(default)]
    pub end_user_ids: Option<String>,
    #[serde(default)]
    pub start_date: Option<String>,
    #[serde(default)]
    pub end_date: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default, rename = "api_key")]
    pub api_key_hash: Option<String>,
    #[serde(default)]
    pub exclude_end_user_ids: Option<String>,
    #[serde(default)]
    pub timezone: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct AgentQueryParams {
    #[serde(default)]
    pub agent_ids: Option<String>,
    #[serde(default)]
    pub start_date: Option<String>,
    #[serde(default)]
    pub end_date: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default, rename = "api_key")]
    pub api_key_hash: Option<String>,
    #[serde(default)]
    pub exclude_agent_ids: Option<String>,
    #[serde(default)]
    pub timezone: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntityQueryParams {
    User(UserQueryParams),
    Team(TeamQueryParams),
    Tag(TagQueryParams),
    Organization(OrganizationQueryParams),
    Customer(CustomerQueryParams),
    Agent(AgentQueryParams),
}

// the five window fields every non-user entity query shares; only the id lists differ
struct WindowFields {
    api_key_hash: Option<String>,
    start_date: Option<String>,
    end_date: Option<String>,
    model: Option<String>,
    timezone: Option<i64>,
}

macro_rules! window_fields {
    ($params:ty) => {
        impl From<&$params> for WindowFields {
            fn from(params: &$params) -> Self {
                Self {
                    api_key_hash: params.api_key_hash.clone(),
                    start_date: params.start_date.clone(),
                    end_date: params.end_date.clone(),
                    model: params.model.clone(),
                    timezone: params.timezone,
                }
            }
        }
    };
}

window_fields!(TagQueryParams);
window_fields!(OrganizationQueryParams);
window_fields!(CustomerQueryParams);
window_fields!(AgentQueryParams);

fn window_entity_query(
    ids: Option<&str>,
    excluded: Vec<String>,
    window: WindowFields,
) -> EntityQuery {
    EntityQuery {
        entity_ids: split_ids(ids),
        exclude_entity_ids: excluded,
        api_key_hash: window.api_key_hash,
        start_date: window.start_date,
        end_date: window.end_date,
        model: window.model,
        timezone_offset_minutes: window.timezone,
        include_current_utc_day: false,
    }
}

#[must_use]
pub fn tag_entity_query(params: TagQueryParams) -> EntityQuery {
    window_entity_query(
        params.tags.as_deref(),
        Vec::new(),
        WindowFields::from(&params),
    )
}

#[must_use]
pub fn organization_entity_query(params: OrganizationQueryParams) -> EntityQuery {
    let window = WindowFields::from(&params);
    let excluded = split_excluded_ids(params.exclude_organization_ids.as_deref());
    window_entity_query(params.organization_ids.as_deref(), excluded, window)
}

#[must_use]
pub fn customer_entity_query(params: CustomerQueryParams) -> EntityQuery {
    let window = WindowFields::from(&params);
    let excluded = split_excluded_ids(params.exclude_end_user_ids.as_deref());
    window_entity_query(params.end_user_ids.as_deref(), excluded, window)
}

#[must_use]
pub fn agent_entity_query(params: AgentQueryParams) -> EntityQuery {
    let window = WindowFields::from(&params);
    let excluded = split_excluded_ids(params.exclude_agent_ids.as_deref());
    window_entity_query(params.agent_ids.as_deref(), excluded, window)
}
