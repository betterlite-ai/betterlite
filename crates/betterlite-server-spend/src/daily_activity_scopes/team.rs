use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_server_management::team_activity::scope::{
    TeamScopeRequest, resolve_team_activity_scope,
};

use crate::daily_activity_scopes::build::{
    ResolvedScope, ScopeSelection, ScopesError, build_scope,
};
use crate::daily_activity_scopes::query::EntityQuery;
use crate::daily_activity_scopes::resolvers::TEAM_RESOLVER;

pub async fn resolve_team(
    auth: &UserAPIKeyAuth,
    query: &EntityQuery,
    lookup: &UserLookup,
    client: Option<PrismaClient<'_>>,
) -> Result<ResolvedScope, ScopesError> {
    let team_ids = query.entity_ids.as_ref().map(|ids| ids.join(","));
    let exclude_team_ids = if query.exclude_entity_ids.is_empty() {
        None
    } else {
        Some(query.exclude_entity_ids.join(","))
    };
    let team_scope = resolve_team_activity_scope(
        lookup,
        auth,
        client,
        TeamScopeRequest {
            team_ids: team_ids.as_deref(),
            exclude_team_ids: exclude_team_ids.as_deref(),
            api_key_hash: query.api_key_hash.as_deref(),
        },
    )
    .await?;
    build_scope(
        &TEAM_RESOLVER,
        query,
        ScopeSelection {
            entity_ids: team_scope.team_ids,
            exclude_entity_ids: team_scope.exclude_team_ids.unwrap_or_default(),
            api_key_filter: team_scope.api_key_filter,
            entity_metadata: Some(team_scope.team_alias_metadata),
        },
    )
}
