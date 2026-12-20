use super::{CacheValue, GrantSource, ServerUnion, ToolsetCache, UnionReads};
use crate::registry::lookup::ServerLookups as _;
use betterlite_auth::admitted_key::key_identity;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use std::future::Future;
mod tests;

// LiteLLM's _get_active_submitted_mcp_server_ids_for_user and invalidate_byom_submitted_servers_cache, on a trait because the workspace denies multiple_inherent_impl
pub trait SubmittedServers {
    fn submitted_for(
        &self,
        auth: Option<&UserAPIKeyAuth>,
    ) -> impl Future<Output = Vec<String>> + Send;

    fn invalidate_submitted(&self, user_id: Option<&str>) -> impl Future<Output = ()> + Send;
}
impl<U: UnionReads, G: GrantSource, C: ToolsetCache> SubmittedServers for ServerUnion<'_, U, G, C> {
    async fn submitted_for(&self, auth: Option<&UserAPIKeyAuth>) -> Vec<String> {
        let Some(user) = auth.and_then(|key| key_identity(key).user_id) else {
            return Vec::new();
        };
        let cache_key = format!("byom_submitted_servers:{user}");
        let cached = match self.cache.get(&cache_key).await {
            Ok(Some(CacheValue::Submitted(ids))) => Some(ids),
            Ok(None) => None,
            Ok(Some(CacheValue::Permissions(_))) => {
                tracing::warn!("Failed to read BYOM submitted MCP server cache: wrong shape");
                None
            }
            Err(error) => {
                tracing::warn!(%error, "Failed to read BYOM submitted MCP server cache");
                None
            }
        };
        let ids = match cached {
            Some(found) => found,
            None => load_submitted(self, user, &cache_key).await,
        };
        ids.into_iter()
            .filter(|id| self.registry.server_by_id(id, None).is_some())
            .collect()
    }

    async fn invalidate_submitted(&self, user_id: Option<&str>) {
        let Some(user) = user_id else {
            return;
        };
        if let Err(error) = self
            .cache
            .delete(&format!("byom_submitted_servers:{user}"))
            .await
        {
            tracing::warn!(%error, "Failed to invalidate BYOM submitted MCP server cache");
        }
    }
}

async fn load_submitted<U, G, C>(
    union: &ServerUnion<'_, U, G, C>,
    user: &str,
    cache_key: &str,
) -> Vec<String>
where
    U: UnionReads,
    G: GrantSource,
    C: ToolsetCache,
{
    let ids = union
        .reads
        .submitted_server_ids(user)
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(%error, "Failed to read BYOM submitted MCP servers from database");
            Vec::new()
        });
    if let Err(error) = union
        .cache
        .set(cache_key, CacheValue::Submitted(ids.clone()), 60)
        .await
    {
        tracing::warn!(%error, "Failed to write BYOM submitted MCP server cache");
    }
    ids
}
