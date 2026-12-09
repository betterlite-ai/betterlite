use serde::Deserialize;

use crate::daily_activity_scopes::query::{
    EntityQuery, TeamQueryParams, UserQueryParams, split_excluded_ids, split_ids,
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

#[must_use]
pub fn tag_entity_query(params: TagQueryParams) -> EntityQuery {
    let entity_ids = split_ids(params.tags.as_deref());
    EntityQuery {
        entity_ids,
        exclude_entity_ids: Vec::new(),
        api_key_hash: params.api_key_hash,
        start_date: params.start_date,
        end_date: params.end_date,
        model: params.model,
        timezone_offset_minutes: params.timezone,
        include_current_utc_day: false,
    }
}

#[must_use]
pub fn organization_entity_query(params: OrganizationQueryParams) -> EntityQuery {
    let entity_ids = split_ids(params.organization_ids.as_deref());
    let exclude_entity_ids = split_excluded_ids(params.exclude_organization_ids.as_deref());
    EntityQuery {
        entity_ids,
        exclude_entity_ids,
        api_key_hash: params.api_key_hash,
        start_date: params.start_date,
        end_date: params.end_date,
        model: params.model,
        timezone_offset_minutes: params.timezone,
        include_current_utc_day: false,
    }
}

#[must_use]
pub fn customer_entity_query(params: CustomerQueryParams) -> EntityQuery {
    let entity_ids = split_ids(params.end_user_ids.as_deref());
    let exclude_entity_ids = split_excluded_ids(params.exclude_end_user_ids.as_deref());
    EntityQuery {
        entity_ids,
        exclude_entity_ids,
        api_key_hash: params.api_key_hash,
        start_date: params.start_date,
        end_date: params.end_date,
        model: params.model,
        timezone_offset_minutes: params.timezone,
        include_current_utc_day: false,
    }
}

#[must_use]
pub fn agent_entity_query(params: AgentQueryParams) -> EntityQuery {
    let entity_ids = split_ids(params.agent_ids.as_deref());
    let exclude_entity_ids = split_excluded_ids(params.exclude_agent_ids.as_deref());
    EntityQuery {
        entity_ids,
        exclude_entity_ids,
        api_key_hash: params.api_key_hash,
        start_date: params.start_date,
        end_date: params.end_date,
        model: params.model,
        timezone_offset_minutes: params.timezone,
        include_current_utc_day: false,
    }
}
