mod tests;

use std::time::Duration;

use betterlite_auth::auth_cache::{WriteOptions, WriteTtl};
use betterlite_mcp::allowed_union::{CacheValue, ToolsetCache, UnionError};

use super::AuthToolsetCache;

// B6591's toolset_perms: and byom_submitted_servers: entries live in the same user_api_key_cache the toolset rows do
impl ToolsetCache for AuthToolsetCache {
    async fn get(&self, key: &str) -> Result<Option<CacheValue>, UnionError> {
        match self.cache.async_get_typed::<CacheValue>(key, false).await {
            Ok(cached) => Ok(cached),
            Err(error) => {
                // DualCache.async_get_cache logs a failed read and answers None, so the rows are read again
                tracing::warn!(%error, key, "the cached MCP permissions are unreadable, reading the rows again");
                Ok(None)
            }
        }
    }

    async fn set(&self, key: &str, value: CacheValue, ttl_secs: u64) -> Result<(), UnionError> {
        let options = WriteOptions {
            ttl: Some(WriteTtl {
                seconds: Duration::from_secs(ttl_secs).as_secs_f64(),
            }),
            local_only: false,
            refresh_ttl: false,
        };
        // DualCache.async_set_cache logs a failed write, and the answer the union built still stands
        if let Err(error) = self.cache.async_set(Some(key), &value, options).await {
            tracing::warn!(%error, key, "the MCP permissions could not be cached");
        }
        Ok(())
    }

    // async_delete_cache has no except arm, so a failed delete reaches the caller
    async fn delete(&self, key: &str) -> Result<(), UnionError> {
        self.cache
            .async_delete_keys(&[key.to_owned()])
            .await
            .map_err(|error| UnionError::Failed(error.to_string()))
    }
}
