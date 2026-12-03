use super::{CacheValue, GrantSource, ServerUnion, ToolsetCache, UnionReads};
use crate::registry::lookup::ServerLookups as _;
use betterlite_auth::admitted_key::key_identity;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
mod tests;

impl<U: UnionReads, G: GrantSource, C: ToolsetCache> ServerUnion<'_, U, G, C> {
    pub async fn submitted_for(&self, auth: Option<&UserAPIKeyAuth>) -> Vec<String> {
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
            None => self.load_submitted(user, &cache_key).await,
        };
        ids.into_iter()
            .filter(|id| self.registry.server_by_id(id, None).is_some())
            .collect()
    }

    async fn load_submitted(&self, user: &str, cache_key: &str) -> Vec<String> {
        let ids = self
            .reads
            .submitted_server_ids(user)
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(%error, "Failed to read BYOM submitted MCP servers from database");
                Vec::new()
            });
        if let Err(error) = self
            .cache
            .set(cache_key, CacheValue::Submitted(ids.clone()), 60)
            .await
        {
            tracing::warn!(%error, "Failed to write BYOM submitted MCP server cache");
        }
        ids
    }

    pub async fn invalidate_submitted(&self, user_id: Option<&str>) {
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
