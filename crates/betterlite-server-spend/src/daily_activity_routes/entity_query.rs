use std::collections::BTreeMap;

use betterlite_server_management::user_activity::query::QueryIssue;

use crate::daily_activity_entities::parse_entity_query;
use crate::daily_activity_entities::query::{
    AgentQueryParams, CustomerQueryParams, EntityQueryParams, OrganizationQueryParams,
    TagQueryParams,
};
use crate::daily_activity_routes::pydantic::{flag, integer};
use crate::daily_activity_scopes::query::{EntityQuery, TeamQueryParams, UserQueryParams};
use crate::daily_activity_scopes::resolvers::Entity;

pub(super) fn entity_query(
    entity: Entity,
    values: &BTreeMap<String, String>,
    issues: &mut Vec<QueryIssue>,
) -> EntityQuery {
    let timezone = integer(values, "timezone", issues);
    match entity {
        Entity::User => {
            let include_current_utc_day = flag(values, "include_current_utc_day", false, issues);
            let params = UserQueryParams {
                start_date: values.get("start_date").cloned(),
                end_date: values.get("end_date").cloned(),
                model: values.get("model").cloned(),
                api_key_hash: values.get("api_key").cloned(),
                user_id: values.get("user_id").cloned(),
                timezone,
                include_current_utc_day,
            };
            parse_entity_query(EntityQueryParams::User(params))
        }
        Entity::Team => {
            let params = TeamQueryParams {
                team_ids: values.get("team_ids").cloned(),
                start_date: values.get("start_date").cloned(),
                end_date: values.get("end_date").cloned(),
                model: values.get("model").cloned(),
                api_key_hash: values.get("api_key").cloned(),
                exclude_team_ids: values.get("exclude_team_ids").cloned(),
                timezone,
            };
            parse_entity_query(EntityQueryParams::Team(params))
        }
        Entity::Tag => {
            let params = TagQueryParams {
                start_date: values.get("start_date").cloned(),
                end_date: values.get("end_date").cloned(),
                model: values.get("model").cloned(),
                api_key_hash: values.get("api_key").cloned(),
                tags: values.get("tags").cloned(),
                timezone,
            };
            parse_entity_query(EntityQueryParams::Tag(params))
        }
        Entity::Organization => {
            let params = OrganizationQueryParams {
                organization_ids: values.get("organization_ids").cloned(),
                start_date: values.get("start_date").cloned(),
                end_date: values.get("end_date").cloned(),
                model: values.get("model").cloned(),
                api_key_hash: values.get("api_key").cloned(),
                exclude_organization_ids: values.get("exclude_organization_ids").cloned(),
                timezone,
            };
            parse_entity_query(EntityQueryParams::Organization(params))
        }
        Entity::Customer => {
            let params = CustomerQueryParams {
                end_user_ids: values.get("end_user_ids").cloned(),
                start_date: values.get("start_date").cloned(),
                end_date: values.get("end_date").cloned(),
                model: values.get("model").cloned(),
                api_key_hash: values.get("api_key").cloned(),
                exclude_end_user_ids: values.get("exclude_end_user_ids").cloned(),
                timezone,
            };
            parse_entity_query(EntityQueryParams::Customer(params))
        }
        Entity::Agent => {
            let params = AgentQueryParams {
                agent_ids: values.get("agent_ids").cloned(),
                start_date: values.get("start_date").cloned(),
                end_date: values.get("end_date").cloned(),
                model: values.get("model").cloned(),
                api_key_hash: values.get("api_key").cloned(),
                exclude_agent_ids: values.get("exclude_agent_ids").cloned(),
                timezone,
            };
            parse_entity_query(EntityQueryParams::Agent(params))
        }
    }
}
