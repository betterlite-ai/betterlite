use async_trait::async_trait;
use axum::http::request::Parts;
use betterlite_config::sections::mcp_toolset_storage::ToolsetLookup;
use indexmap::IndexSet;

// ast-grep-ignore: no-long-names - LiteLLM's constant name, so the rule it ports stays findable
pub const DEFAULT_MCP_NAMESPACE_CSV_MAX_TOKENS: usize = 16;
// ast-grep-ignore: no-long-names - LiteLLM's constant name, so the rule it ports stays findable
pub const DEFAULT_MCP_ACCESS_GROUP_NEGATIVE_CACHE_TTL: f64 = 10.0;
pub const ACCESS_GROUP_CACHE_KEY_PREFIX: &str = "mcp_access_group_exists:";

// The reads the four path routes resolve names through: B4731, B743, B10147, B4669 and B733
#[async_trait]
pub trait McpPathLookups: Send + Sync {
    async fn server_by_name(&self, name: &str, client_ip: Option<&str>) -> bool;

    fn has_database(&self) -> bool;

    async fn toolset_by_name_cached(&self, name: &str) -> ToolsetLookup;

    async fn servers_from_access_groups(&self, access_groups: &[String]) -> Vec<String>;

    async fn cached_access_group(&self, key: &str) -> Option<bool>;

    async fn store_access_group(&self, key: &str, exists: bool, ttl_secs: f64);

    fn management_object_ttl(&self) -> f64;

    fn client_ip(&self, parts: &Parts) -> Option<String>;
}

// _resolve_mcp_csv_tokens: trim, dedupe, cap, then keep the servers and access groups in input order
pub async fn resolve_csv_tokens(
    segment: &str,
    client_ip: Option<&str>,
    lookups: &dyn McpPathLookups,
) -> Vec<String> {
    let mut tokens = IndexSet::new();
    for raw in segment.split(',') {
        let token = raw.trim();
        if token.is_empty() || !tokens.insert(token.to_owned()) {
            continue;
        }
        // ast-grep-ignore: no-long-names - LiteLLM's constant name keeps the cap findable
        if tokens.len() >= DEFAULT_MCP_NAMESPACE_CSV_MAX_TOKENS {
            break;
        }
    }
    let mut resolved = Vec::new();
    for token in &tokens {
        // LiteLLM asks the registry first, and only an unknown name reaches the access group cache
        let known = lookups.server_by_name(token, client_ip).await
            || is_access_group_cached(token, lookups).await;
        if known {
            resolved.push(token.clone());
        }
    }
    resolved
}

// _is_mcp_access_group_cached: the cached answer first, then the group's servers under the two TTLs
pub async fn is_access_group_cached(name: &str, lookups: &dyn McpPathLookups) -> bool {
    let key = format!("{ACCESS_GROUP_CACHE_KEY_PREFIX}{name}");
    if let Some(cached) = lookups.cached_access_group(&key).await {
        return cached;
    }
    let groups = [name.to_owned()];
    let exists = !lookups.servers_from_access_groups(&groups).await.is_empty();
    let ttl_secs = if exists {
        lookups.management_object_ttl()
    } else {
        // ast-grep-ignore: no-long-names - LiteLLM's constant name keeps the negative TTL findable
        DEFAULT_MCP_ACCESS_GROUP_NEGATIVE_CACHE_TTL
    };
    lookups.store_access_group(&key, exists, ttl_secs).await;
    exists
}
