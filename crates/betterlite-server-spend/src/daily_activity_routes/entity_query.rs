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

// Each entity query reads the same window fields and timezone, and reads its id list under the list's own field name
macro_rules! windowed_params {
    ($name:ident, $params:path, $($field:ident),*) => {
        fn $name(values: &BTreeMap<String, String>, timezone: Option<i64>) -> $params {
            $params {
                $($field: values.get(stringify!($field)).cloned(),)*
                start_date: values.get("start_date").cloned(),
                end_date: values.get("end_date").cloned(),
                model: values.get("model").cloned(),
                api_key_hash: values.get("api_key").cloned(),
                timezone,
            }
        }
    };
}

windowed_params!(tag_params, TagQueryParams, tags);
windowed_params!(team_params, TeamQueryParams, team_ids, exclude_team_ids);
windowed_params!(
    organization_params,
    OrganizationQueryParams,
    organization_ids,
    exclude_organization_ids
);
windowed_params!(
    customer_params,
    CustomerQueryParams,
    end_user_ids,
    exclude_end_user_ids
);
windowed_params!(agent_params, AgentQueryParams, agent_ids, exclude_agent_ids);

pub(super) fn entity_query(
    entity: Entity,
    values: &BTreeMap<String, String>,
    issues: &mut Vec<QueryIssue>,
) -> EntityQuery {
    let timezone = integer(values, "timezone", issues);
    let params = match entity {
        Entity::User => EntityQueryParams::User(UserQueryParams {
            user_id: values.get("user_id").cloned(),
            start_date: values.get("start_date").cloned(),
            end_date: values.get("end_date").cloned(),
            model: values.get("model").cloned(),
            api_key_hash: values.get("api_key").cloned(),
            timezone,
            include_current_utc_day: flag(values, "include_current_utc_day", false, issues),
        }),
        Entity::Team => EntityQueryParams::Team(team_params(values, timezone)),
        Entity::Tag => EntityQueryParams::Tag(tag_params(values, timezone)),
        Entity::Organization => {
            EntityQueryParams::Organization(organization_params(values, timezone))
        }
        Entity::Customer => EntityQueryParams::Customer(customer_params(values, timezone)),
        Entity::Agent => EntityQueryParams::Agent(agent_params(values, timezone)),
    };
    parse_entity_query(params)
}
