use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_cache::{WriteOptions, WriteTtl};
use betterlite_config::sections::mcp_toolset_storage::{ToolsetLookup, sql::MCPToolsetRepository};
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_mcp::access_group_servers::servers_from_access_groups;
use betterlite_mcp::registry::lookup::ServerLookups as _;
use betterlite_mcp::toolset_cache::lookup::toolset_by_name_cached;
use betterlite_models::decisions::Json;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_server_mcp::mcp_path_routes::lookups::McpPathLookups;
use http::request::Parts;

use super::{Ports, admission::client_ip};
use crate::app::mcp::toolsets::cache::AuthToolsetCache;

#[async_trait]
impl McpPathLookups for Ports {
    async fn server_by_name(&self, name: &str, client_ip: Option<&str>) -> bool {
        self.mcp
            .core
            .registry
            .servers
            .read()
            .await
            .server_by_name(name, client_ip)
            .is_some()
    }

    fn has_database(&self) -> bool {
        self.mcp.tokens.credentials.stores.is_some()
    }

    async fn toolset_by_name_cached(&self, name: &str) -> ToolsetLookup {
        let cache = AuthToolsetCache {
            cache: Arc::clone(&self.state.shared.auth_cache),
        };
        let rows = MCPToolsetRepository {
            client: self
                .mcp
                .tokens
                .credentials
                .stores
                .as_ref()
                .map(RoutedStores::client),
            publish: redis_config_change_publisher(None),
        };
        toolset_by_name_cached(&cache, &rows, name).await
    }

    async fn servers_from_access_groups(&self, access_groups: &[String]) -> Vec<String> {
        let servers = &self.mcp.core.registry.servers;
        let store = self.group_rows();
        servers_from_access_groups(servers, store.as_ref(), access_groups, false)
            .await
            .inspect_err(|error| tracing::warn!(%error, "MCP group read failed"))
            .unwrap_or_default()
    }

    async fn cached_access_group(&self, key: &str) -> Option<bool> {
        let cached = self.state.shared.auth_cache.async_get(key, false).await?;
        let Json::Bool(answer) = cached else {
            return None;
        };
        Some(answer)
    }

    async fn store_access_group(&self, key: &str, exists: bool, ttl_secs: f64) {
        let options = WriteOptions {
            ttl: Some(WriteTtl { seconds: ttl_secs }),
            local_only: false,
            refresh_ttl: false,
        };
        if let Err(error) = self
            .state
            .shared
            .auth_cache
            .async_set(Some(key), &exists, options)
            .await
        {
            tracing::warn!(%error, "MCP group cache write failed");
        }
    }

    fn management_object_ttl(&self) -> f64 {
        self.state.shared.auth_cache.management_object_ttl()
    }
    fn client_ip(&self, parts: &Parts) -> Option<String> {
        client_ip(parts, &self.state.trusted_network.settings)
    }
}
