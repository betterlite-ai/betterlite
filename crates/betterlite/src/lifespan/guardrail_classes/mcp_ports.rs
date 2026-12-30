use std::collections::BTreeSet;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_end_users::object::{EndUserObjectError, EndUserObjects, EndUserRequest};
use betterlite_auth::auth_end_users::postgres::DatabaseEndUsers;
use betterlite_auth::end_user_registry::EndUserRegistry;
use betterlite_config::types::Config;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::identity_rows::end_user::LiteLLMEndUserTable;
use betterlite_db::mcp::table_access::store::McpTableStore;
use betterlite_guardrails::mcp_end_user_permission::ports::{
    AccessGroupServers, EndUserPermissions,
};
use betterlite_guardrails::mcp_security::ports::RegisteredServers;
use betterlite_mcp::access_group_servers::servers_from_access_groups;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_server::state::end_user_identity::production_end_users;
use betterlite_server_guardrails::guardrail_dispatch::ports::McpPorts;
use betterlite_server_ops::server_registries::mcp::McpRegistry;
use tokio::sync::OnceCell;
use tokio_util::task::TaskTracker;

use crate::deployment_sync::ports::DatabaseHandle;
use crate::lifespan::auth_cache::{AuthCacheArc, GatewayAuthCache};

// the class ports exist before startup makes the MCP registry and opens the database, so they read both through this slot
pub(in crate::lifespan) type McpSlot = Arc<OnceCell<McpReads>>;

pub(in crate::lifespan) struct McpReads {
    registry: Arc<McpRegistry>,
    database: Option<McpDatabase>,
}

struct McpDatabase {
    stores: RoutedStores,
    end_users: Arc<DatabaseEndUsers>,
    cache: AuthCacheArc,
}

// what startup hands the slot once the registry and the database exist
#[derive(Clone, Copy)]
pub(in crate::lifespan) struct McpFill<'boot> {
    pub(in crate::lifespan) registry: &'boot Arc<McpRegistry>,
    pub(in crate::lifespan) database: Option<&'boot DatabaseHandle>,
    pub(in crate::lifespan) auth_cache: &'boot GatewayAuthCache,
    pub(in crate::lifespan) config: &'boot Config,
    pub(in crate::lifespan) tasks: &'boot TaskTracker,
}

pub(in crate::lifespan) fn fill(slot: &McpSlot, inputs: McpFill<'_>) {
    let deadline_seconds = inputs.config.sections.database_failures.deadline_seconds;
    let database = inputs.database.map(|handle| {
        let stores = RoutedStores::from(handle);
        let end_users = production_end_users(&stores, deadline_seconds, inputs.tasks);
        McpDatabase {
            stores,
            end_users,
            cache: Arc::clone(&inputs.auth_cache.cache),
        }
    });
    let reads = McpReads {
        registry: Arc::clone(inputs.registry),
        database,
    };
    if slot.set(reads).is_err() {
        tracing::warn!("the MCP guardrail ports were already filled");
    }
}

pub(in crate::lifespan) fn mcp_ports(slot: &McpSlot, config: &Config) -> McpPorts {
    let settings = &config.sections.end_user_registry;
    McpPorts {
        end_users: Arc::new(LiveEndUsers {
            slot: Arc::clone(slot),
            registry: EndUserRegistry::new(settings.clone()),
            max_end_user_budget_id: settings.max_end_user_budget_id.clone(),
        }),
        access_groups: Arc::new(LiveAccessGroups(Arc::clone(slot))),
        servers: Arc::new(LiveServers(Arc::clone(slot))),
    }
}

struct LiveEndUsers {
    slot: McpSlot,
    registry: EndUserRegistry,
    max_end_user_budget_id: Option<String>,
}

#[async_trait]
impl EndUserPermissions for LiveEndUsers {
    // _fetch_end_user_object: get_end_user_object over the auth checks' cache; with no database the class reads NoDatabase as no row
    async fn end_user(
        &self,
        end_user_id: &str,
    ) -> Result<Option<LiteLLMEndUserTable>, EndUserObjectError> {
        let Some(database) = self.slot.get().and_then(|reads| reads.database.as_ref()) else {
            return Err(EndUserObjectError::NoDatabase);
        };
        let objects = EndUserObjects {
            rows: Some(database.end_users.as_ref()),
            budgets: Some(database.end_users.as_ref()),
            cache: database.cache.as_ref(),
            registry: &self.registry,
            store: database.stores.writer.as_ref(),
            max_end_user_budget_id: self.max_end_user_budget_id.as_deref(),
        };
        let request = EndUserRequest {
            end_user_id: Some(end_user_id),
            key_end_user_budget_id: None,
            token_end_user_max_budget: None,
        };
        objects.get_end_user_object(&request).await
    }
}

struct LiveAccessGroups(McpSlot);

#[async_trait]
impl AccessGroupServers for LiveAccessGroups {
    // _get_mcp_servers_from_access_groups with requires_fresh_policy False: a failed read logs and adds no server
    async fn servers(&self, access_groups: &[String]) -> Vec<String> {
        let Some(reads) = self.0.get() else {
            return Vec::new();
        };
        let rows = reads.database.as_ref().and_then(|database| {
            McpTableStore::new(
                Some(database.stores.client()),
                redis_config_change_publisher(None),
            )
            .ok()
        });
        let servers = &reads.registry.servers;
        match servers_from_access_groups(servers, rows.as_ref(), access_groups, false).await {
            Ok(server_ids) => server_ids,
            Err(error) => {
                tracing::warn!("Failed to get MCP servers from access groups: {error}");
                Vec::new()
            }
        }
    }
}

struct LiveServers(McpSlot);

#[async_trait]
impl RegisteredServers for LiveServers {
    // get_registry's keys, the config and database server ids together
    async fn server_ids(&self) -> BTreeSet<String> {
        let Some(reads) = self.0.get() else {
            return BTreeSet::new();
        };
        reads.registry.servers.read().await.get_all_mcp_server_ids()
    }
}
