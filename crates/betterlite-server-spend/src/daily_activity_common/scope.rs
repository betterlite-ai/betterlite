use betterlite_analytics::canonical_date::{
    InvalidDateRange, PublicFailure, parse_canonical_date_range, raise_public,
};
use betterlite_server_management::team_activity::date_range::aggregated_date_range_error;

use crate::daily_activity_entities::agent::AgentScopes;
use crate::daily_activity_entities::{EntityScopeContext, resolve_entity_scope};
use crate::daily_activity_scopes::build::ResolvedScope;
use crate::daily_activity_scopes::query::EntityQuery;
use crate::daily_activity_scopes::resolvers::Entity;

use super::error::DailyActivityScopeError;

// _date_range_error: the user aggregated route only parses canonical dates, every other route also bounds the range
#[must_use]
pub fn date_range_error(query: &EntityQuery, user_aggregated: bool) -> Option<InvalidDateRange> {
    if user_aggregated {
        return parse_canonical_date_range(query.start_date.as_deref(), query.end_date.as_deref())
            .err();
    }
    let reason =
        aggregated_date_range_error(query.start_date.as_deref(), query.end_date.as_deref())
            .err()
            .map(|error| error.to_string())?;
    Some(InvalidDateRange { reason })
}

// _resolved_scope: a bad range is the 400 before the resolver runs, and the resolver's denial is the 403 or 404
pub async fn resolved_scope<Agents>(
    entity: Entity,
    context: &EntityScopeContext<'_, Agents>,
    query: &EntityQuery,
    user_aggregated: bool,
) -> Result<ResolvedScope, DailyActivityScopeError>
where
    Agents: AgentScopes,
{
    let Some(range) = date_range_error(query, user_aggregated) else {
        return Ok(resolve_entity_scope(entity, context, query).await?);
    };
    Err(DailyActivityScopeError::Public(raise_public(
        PublicFailure::InvalidDateRange(range),
    )))
}
