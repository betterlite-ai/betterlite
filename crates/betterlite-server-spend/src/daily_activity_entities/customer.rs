use betterlite_analytics::canonical_date::{ScopeDenial, ScopeDenied};
use betterlite_auth::auth_key_lookup;
use betterlite_server_management::customer_read::scope::{
    customer_activity_is_admin, customer_daily_activity_scope,
};
use betterlite_server_management::customer_read::store::PostgresCustomerReadStore;

use crate::daily_activity_entities::metadata::{alias_metadata, metadata_scope};
use crate::daily_activity_entities::resolvers::CUSTOMER_RESOLVER;
use crate::daily_activity_entities::{EntityScopeContext, EntityScopeError};
use crate::daily_activity_scopes::build::ResolvedScope;
use crate::daily_activity_scopes::query::EntityQuery;

// _resolve_customer: the admin check comes before the alias read, and only proxy admins pass it
pub async fn resolve_customer<Agents>(
    context: &EntityScopeContext<'_, Agents>,
    query: &EntityQuery,
) -> Result<ResolvedScope, EntityScopeError>
where
    Agents: Sync,
{
    let role = auth_key_lookup::key_identity(context.auth)
        .user_role
        .as_ref()
        .map(ToString::to_string);
    if !customer_activity_is_admin(role.as_deref()) {
        let label = role.as_deref().unwrap_or("None");
        return Err(EntityScopeError::Denied(ScopeDenied {
            status: ScopeDenial::Forbidden,
            reason: format!("Admin-only endpoint. Your user role={label}"),
        }));
    }
    let database = context.store();
    let store = PostgresCustomerReadStore {
        store: database.as_ref(),
    };
    let scope = customer_daily_activity_scope(&store, query.entity_ids.as_deref()).await?;
    metadata_scope(
        &CUSTOMER_RESOLVER,
        query,
        scope.end_user_ids,
        alias_metadata(scope.end_user_metadata, "alias"),
    )
}
