use betterlite_server_management::list_api::plan::query::decode_list_query;
use betterlite_server_management::user_activity::query::QueryIssue;

use super::query::{API_KEY_LIMIT, SEARCH_LIMIT, entity_params, limit_value, search_text};
use crate::daily_activity_entities::parse_entity_query;
use crate::daily_activity_scopes::query::EntityQuery;
use crate::daily_activity_scopes::resolvers::Entity;

pub struct ParsedQuery {
    pub query: EntityQuery,
    pub issues: Vec<QueryIssue>,
    pub search: Result<String, QueryIssue>,
    pub api_key_limit: i64,
    pub search_limit: i64,
}

// every parse step both handlers run over one raw query string, for each entity shape, so the fuzz target and its corpus replay reach them all
#[must_use]
pub fn parse_query(bytes: &[u8]) -> Vec<ParsedQuery> {
    let values = decode_list_query(bytes).last_value;
    let mut parsed = Vec::new();
    for entity in [
        Entity::User,
        Entity::Team,
        Entity::Tag,
        Entity::Organization,
        Entity::Customer,
        Entity::Agent,
    ] {
        let mut issues = Vec::new();
        let params = entity_params(entity, &values, &mut issues);
        let search = search_text(values.get("search").map(String::as_str));
        let api_key_limit = limit_value(&mut issues, &values, &API_KEY_LIMIT);
        let search_limit = limit_value(&mut issues, &values, &SEARCH_LIMIT);
        parsed.push(ParsedQuery {
            query: parse_entity_query(params),
            issues,
            search,
            api_key_limit,
            search_limit,
        });
    }
    parsed
}
