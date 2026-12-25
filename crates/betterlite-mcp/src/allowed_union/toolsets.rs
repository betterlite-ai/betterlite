use super::{CacheValue, GrantSource, ServerUnion, ToolsetCache, UnionError, UnionReads};
use std::collections::BTreeMap;
use std::future::Future;
mod tests;

// LiteLLM's resolve_toolset_tool_permissions, on a trait because the workspace denies multiple_inherent_impl
pub trait ToolsetPermissions {
    fn resolve_toolset_permissions(
        &self,
        ids: &[String],
        requires_fresh_policy: bool,
    ) -> impl Future<Output = Result<BTreeMap<String, Vec<String>>, UnionError>> + Send;
}

// the toolset rows and the cache alone, so the object permission reads resolve toolsets without the union's grant source
pub struct ToolsetResolver<'deps, U: UnionReads, C: ToolsetCache> {
    pub reads: &'deps U,
    pub cache: &'deps C,
    pub ttl_secs: u64,
}

impl<U: UnionReads, G: GrantSource, C: ToolsetCache> ToolsetPermissions
    for ServerUnion<'_, U, G, C>
{
    async fn resolve_toolset_permissions(
        &self,
        ids: &[String],
        requires_fresh_policy: bool,
    ) -> Result<BTreeMap<String, Vec<String>>, UnionError> {
        let resolver = ToolsetResolver {
            reads: &self.reads,
            cache: &self.cache,
            ttl_secs: self.settings.toolset_ttl_secs,
        };
        resolver
            .resolve_toolset_permissions(ids, requires_fresh_policy)
            .await
    }
}

impl<U: UnionReads, C: ToolsetCache> ToolsetPermissions for ToolsetResolver<'_, U, C> {
    async fn resolve_toolset_permissions(
        &self,
        ids: &[String],
        requires_fresh_policy: bool,
    ) -> Result<BTreeMap<String, Vec<String>>, UnionError> {
        if ids.is_empty() || !self.reads.has_database() {
            return Ok(BTreeMap::new());
        }
        match toolset_permissions(self, ids, requires_fresh_policy).await {
            Ok(permissions) => Ok(permissions),
            Err(error) if requires_fresh_policy => Err(error),
            Err(error) => {
                tracing::warn!(%error, "Failed to resolve toolset permissions");
                Ok(BTreeMap::new())
            }
        }
    }
}

async fn toolset_permissions<U, C>(
    resolver: &ToolsetResolver<'_, U, C>,
    ids: &[String],
    requires_fresh_policy: bool,
) -> Result<BTreeMap<String, Vec<String>>, UnionError>
where
    U: UnionReads,
    C: ToolsetCache,
{
    let mut sorted = ids.to_vec();
    sorted.sort();
    let key = format!("toolset_perms:{}", sorted.join(","));
    if !requires_fresh_policy {
        match resolver.cache.get(&key).await? {
            Some(CacheValue::Permissions(permissions)) => return Ok(permissions),
            Some(CacheValue::Submitted(_)) => return Err(UnionError::CacheShape),
            None => {}
        }
    }
    let rows = resolver.reads.toolsets(ids, requires_fresh_policy).await?;
    let mut permissions: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for tool in rows.into_iter().flat_map(|row| row.tools) {
        let names = permissions.entry(tool.server_id).or_default();
        if !names.contains(&tool.tool_name) {
            names.push(tool.tool_name);
        }
    }
    resolver
        .cache
        .set(
            &key,
            CacheValue::Permissions(permissions.clone()),
            resolver.ttl_secs,
        )
        .await?;
    Ok(permissions)
}
