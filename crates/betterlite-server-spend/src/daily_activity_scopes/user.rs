use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_server_management::team_activity::scope::ApiKeyFilter;
// ast-grep-ignore: no-long-names
use betterlite_server_management::user_activity_scope::resolve_user_daily_activity_entity_ids;

use crate::daily_activity_scopes::build::{
    ResolvedScope, ScopeSelection, ScopesError, build_scope,
};
use crate::daily_activity_scopes::query::EntityQuery;
use crate::daily_activity_scopes::resolvers::USER_RESOLVER;

pub fn resolve_user(
    auth: &UserAPIKeyAuth,
    query: &EntityQuery,
) -> Result<ResolvedScope, ScopesError> {
    let requested = query.entity_ids.as_ref().and_then(|ids| ids.first());
    // ast-grep-ignore: no-long-names
    let entity_ids = resolve_user_daily_activity_entity_ids(requested.map(String::as_str), auth)
        .map_err(ScopesError::from)?;
    build_scope(
        &USER_RESOLVER,
        query,
        ScopeSelection {
            entity_ids,
            exclude_entity_ids: query.exclude_entity_ids.clone(),
            api_key_filter: query.api_key_hash.clone().map(ApiKeyFilter::One),
            entity_metadata: None,
        },
    )
}
