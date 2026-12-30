use betterlite_auth::admitted_key;
use betterlite_auth::resolved_key::auth::user_api_key_has_admin_view;
use betterlite_server_management::organization_activity::scope::{
    OrganizationActivityCaller, resolve_daily_activity_scope,
};
use betterlite_server_management::organization_activity::store::PostgresActivityStore;

use crate::daily_activity_entities::metadata::{alias_metadata, metadata_scope};
use crate::daily_activity_entities::resolvers::ORGANIZATION_RESOLVER;
use crate::daily_activity_entities::{EntityScopeContext, EntityScopeError};
use crate::daily_activity_scopes::build::ResolvedScope;
use crate::daily_activity_scopes::query::EntityQuery;

// _resolve_organization: the administered organizations, their aliases, and B058's 403 passed through
pub async fn resolve_organization<Agents>(
    context: &EntityScopeContext<'_, Agents>,
    query: &EntityQuery,
) -> Result<ResolvedScope, EntityScopeError>
where
    Agents: Sync,
{
    let stores = context.stores();
    let store = PostgresActivityStore {
        client: stores.client(),
    };
    let identity = admitted_key::key_identity(context.auth);
    let caller = OrganizationActivityCaller {
        user_id: identity.user_id,
        admin_view: user_api_key_has_admin_view(context.auth),
    };
    let scope = resolve_daily_activity_scope(&store, caller, query.entity_ids.as_deref()).await?;
    metadata_scope(
        &ORGANIZATION_RESOLVER,
        query,
        scope.organization_ids,
        alias_metadata(scope.organization_metadata, "organization_alias"),
    )
}
