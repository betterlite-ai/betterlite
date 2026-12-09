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
    let TagQueryParams {
        start_date,
        end_date,
        model,
        api_key_hash,
        tags,
        timezone,
    } = params;
    EntityQuery {
        entity_ids: split_ids(tags.as_deref()),
        exclude_entity_ids: Vec::new(),
        api_key_hash,
        start_date,
        end_date,
        model,
        timezone_offset_minutes: timezone,
        include_current_utc_day: false,
    }
}

#[must_use]
pub fn organization_entity_query(params: OrganizationQueryParams) -> EntityQuery {
    let OrganizationQueryParams {
        organization_ids,
        start_date,
        end_date,
        model,
        api_key_hash,
        exclude_organization_ids,
        timezone,
    } = params;
    EntityQuery {
        entity_ids: split_ids(organization_ids.as_deref()),
        exclude_entity_ids: split_excluded_ids(exclude_organization_ids.as_deref()),
        api_key_hash,
        start_date,
        end_date,
        model,
        timezone_offset_minutes: timezone,
        include_current_utc_day: false,
    }
}

#[must_use]
pub fn customer_entity_query(params: CustomerQueryParams) -> EntityQuery {
    let CustomerQueryParams {
        end_user_ids,
        start_date,
        end_date,
        model,
        api_key_hash,
        exclude_end_user_ids,
        timezone,
    } = params;
    EntityQuery {
        entity_ids: split_ids(end_user_ids.as_deref()),
        exclude_entity_ids: split_excluded_ids(exclude_end_user_ids.as_deref()),
        api_key_hash,
        start_date,
        end_date,
        model,
        timezone_offset_minutes: timezone,
        include_current_utc_day: false,
    }
}

#[must_use]
pub fn agent_entity_query(params: AgentQueryParams) -> EntityQuery {
    let AgentQueryParams {
        agent_ids,
        start_date,
        end_date,
        model,
        api_key_hash,
        exclude_agent_ids,
        timezone,
    } = params;
    EntityQuery {
        entity_ids: split_ids(agent_ids.as_deref()),
        exclude_entity_ids: split_excluded_ids(exclude_agent_ids.as_deref()),
        api_key_hash,
        start_date,
        end_date,
        model,
        timezone_offset_minutes: timezone,
        include_current_utc_day: false,
    }
}
