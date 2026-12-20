use betterlite_analytics::canonical_date::ScopeDenied;
use betterlite_db::daily_activity_contracts::DailyActivityScope;
use betterlite_db::daily_activity_contracts::identifiers::DailyActivityError;
use betterlite_server_base::management_guards::error::ManagementGuardError;
use betterlite_server_management::team_activity::error::TeamActivityError;
use betterlite_server_management::team_activity::scope::ApiKeyFilter;
use betterlite_server_management::user_activity_scope::error::UserActivityScopeError;

use crate::daily_activity::recovery::scope::{ScopeIds, ScopeRequest, daily_activity_scope};
use crate::daily_activity::rollups::EntityMetadata;
use crate::daily_activity_scopes::query::EntityQuery;
use crate::daily_activity_scopes::resolvers::EntityScopeResolver;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeSelection {
    pub entity_ids: Option<Vec<String>>,
    pub exclude_entity_ids: Vec<String>,
    pub api_key_filter: Option<ApiKeyFilter>,
    pub entity_metadata: Option<EntityMetadata>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedScope {
    pub scope: DailyActivityScope,
    pub entity_metadata: Option<EntityMetadata>,
}

#[derive(Debug, thiserror::Error)]
pub enum ScopesError {
    #[error("{}", .0.reason)]
    Denied(ScopeDenied),
    #[error(transparent)]
    Caller(#[from] ManagementGuardError),
    #[error(transparent)]
    Team(#[from] TeamActivityError),
    #[error(transparent)]
    Scope(#[from] DailyActivityError),
}

impl From<UserActivityScopeError> for ScopesError {
    fn from(error: UserActivityScopeError) -> Self {
        match error {
            UserActivityScopeError::Denied(denied) => Self::Denied(denied),
            UserActivityScopeError::Caller(caller) => Self::Caller(caller),
        }
    }
}

pub fn build_scope(
    resolver: &EntityScopeResolver,
    query: &EntityQuery,
    selection: ScopeSelection,
) -> Result<ResolvedScope, ScopesError> {
    let api_key = selection.api_key_filter.map(|filter| match filter {
        ApiKeyFilter::One(key) => ScopeIds::One(key),
        ApiKeyFilter::Many(keys) => ScopeIds::Many(keys),
    });
    let scope = daily_activity_scope(ScopeRequest {
        table: resolver.table,
        entity_id_field: resolver.entity_id_field,
        entity_id: selection.entity_ids.map(ScopeIds::Many),
        exclude_entity_ids: selection.exclude_entity_ids,
        api_key,
        start_date: query.start_date.as_deref().unwrap_or(""),
        end_date: query.end_date.as_deref().unwrap_or(""),
        model: query.model.as_deref(),
        timezone_offset_minutes: query.timezone_offset_minutes,
        include_current_utc_day: query.include_current_utc_day,
    })?;
    Ok(ResolvedScope {
        scope,
        entity_metadata: selection.entity_metadata,
    })
}
