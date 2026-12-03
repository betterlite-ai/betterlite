use super::{CacheValue, GrantSource, ServerUnion, ToolsetCache, UnionError, UnionReads};
use std::collections::BTreeMap;
mod tests;

impl<U: UnionReads, G: GrantSource, C: ToolsetCache> ServerUnion<'_, U, G, C> {
    pub async fn resolve_toolset_permissions(
        &self,
        ids: &[String],
        requires_fresh_policy: bool,
    ) -> Result<BTreeMap<String, Vec<String>>, UnionError> {
        if ids.is_empty() || !self.reads.has_database() {
            return Ok(BTreeMap::new());
        }
        match self.toolset_permissions(ids, requires_fresh_policy).await {
            Ok(permissions) => Ok(permissions),
            Err(error) if requires_fresh_policy => Err(error),
            Err(error) => {
                tracing::warn!(%error, "Failed to resolve toolset permissions");
                Ok(BTreeMap::new())
            }
        }
    }

    async fn toolset_permissions(
        &self,
        ids: &[String],
        fresh: bool,
    ) -> Result<BTreeMap<String, Vec<String>>, UnionError> {
        let mut sorted = ids.to_vec();
        sorted.sort();
        let key = format!("toolset_perms:{}", sorted.join(","));
        if !fresh {
            match self.cache.get(&key).await? {
                Some(CacheValue::Permissions(permissions)) => return Ok(permissions),
                Some(CacheValue::Submitted(_)) => return Err(UnionError::CacheShape),
                None => {}
            }
        }
        let mut permissions: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for row in self.reads.toolsets(ids, fresh).await? {
            for tool in row.tools {
                let names = permissions.entry(tool.server_id).or_default();
                if !names.contains(&tool.tool_name) {
                    names.push(tool.tool_name);
                }
            }
        }
        self.cache
            .set(
                &key,
                CacheValue::Permissions(permissions.clone()),
                self.settings.toolset_ttl_secs,
            )
            .await?;
        Ok(permissions)
    }
}
