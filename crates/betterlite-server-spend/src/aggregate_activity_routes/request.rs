use std::collections::BTreeMap;

use axum::response::Response;
use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_server_management::list_api::plan::query::decode_list_query;
use betterlite_server_management::user_activity::query::QueryIssue;

use super::error::render;
use super::query::entity_params;
use super::state::{AggregateActivityState, ReportSource, dependencies};
use crate::daily_activity_entities::parse_entity_query;
use crate::daily_activity_scopes::query::EntityQuery;
use crate::daily_activity_scopes::resolvers::Entity;

pub(super) struct Prepared<'state> {
    pub(super) query: EntityQuery,
    pub(super) reports: ReportSource<'state>,
    pub(super) lookup: &'state UserLookup,
    pub(super) values: BTreeMap<String, String>,
    pub(super) issues: Vec<QueryIssue>,
}

// FastAPI solves dependencies first: the entity query's issues are collected, then the database handle is checked, and only then does the route report a 422
pub(super) fn prepare<'state>(
    entity: Entity,
    state: &'state AggregateActivityState,
    raw: Option<&str>,
) -> Result<Prepared<'state>, Box<Response>> {
    // Starlette's QueryParams keeps the last value of a repeated parameter, so only that one is validated
    let values = decode_list_query(raw.unwrap_or_default().as_bytes()).last_value;
    let mut issues = Vec::new();
    let params = entity_params(entity, &values, &mut issues);
    let (reports, lookup) = dependencies(state).map_err(|error| Box::new(render(&error)))?;
    Ok(Prepared {
        query: parse_entity_query(params),
        reports,
        lookup,
        values,
        issues,
    })
}
