use betterlite_auth::admitted_key;
use betterlite_auth::auth_key_lookup;
use betterlite_auth::resolved_key::auth::user_api_key_has_admin_view;
use betterlite_server_management::tag_reads::postgres::PostgresTagReadStore;
use betterlite_server_management::tag_reads::scope::{
    TagApiKeyFilter, TagReadCaller, daily_api_key_filter,
};
use betterlite_server_management::team_activity::scope::ApiKeyFilter;

use crate::daily_activity_entities::resolvers::TAG_RESOLVER;
use crate::daily_activity_entities::{EntityScopeContext, EntityScopeError};
use crate::daily_activity_scopes::build::{ResolvedScope, ScopeSelection, build_scope};
use crate::daily_activity_scopes::query::EntityQuery;

// _resolve_tag: the caller's key filter, the tags exactly as requested, and no metadata
pub async fn resolve_tag<Agents>(
    context: &EntityScopeContext<'_, Agents>,
    query: &EntityQuery,
) -> Result<ResolvedScope, EntityScopeError>
where
    Agents: Sync,
{
    let admitted = admitted_key::key_identity(context.auth);
    let identity = auth_key_lookup::key_identity(context.auth);
    let caller = TagReadCaller {
        user_id: identity.user_id,
        current_api_key_hash: admitted.token_hash.map(str::to_owned),
        user_role: identity.user_role,
        admin_view: user_api_key_has_admin_view(context.auth),
    };
    let store = PostgresTagReadStore {
        store: context.store(),
    };
    let filter = daily_api_key_filter(&store, &caller, query.api_key_hash.as_deref()).await?;
    let api_key_filter = match filter {
        TagApiKeyFilter::Requested(key) => key.map(ApiKeyFilter::One),
        TagApiKeyFilter::Keys(keys) => Some(ApiKeyFilter::Many(keys)),
    };
    let selection = ScopeSelection {
        entity_ids: query.entity_ids.clone(),
        exclude_entity_ids: query.exclude_entity_ids.clone(),
        api_key_filter,
        entity_metadata: None,
    };
    Ok(build_scope(&TAG_RESOLVER, query, selection)?)
}
