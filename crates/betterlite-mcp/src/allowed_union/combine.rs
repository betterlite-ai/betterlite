use super::caller::Caller;
use super::open::{OpenChannels as _, ordered};
use super::submitted::SubmittedServers as _;
use super::{GrantSource, ServerUnion, ToolsetCache, UnionError, UnionReads};
use crate::access::{AccessScope, ServerAccess};
use crate::registry::lookup::ServerLookups as _;
use crate::registry::table::ServerTables as _;
use crate::server_grants::NO_MCP_SERVERS;
use betterlite_auth::agent_policy::admission::managed_agent_policy;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::source_auth::source_identity;
use betterlite_db::managed_resource_rows::mcp::McpServerTable;
use betterlite_db::mcp_stored_contracts::MCPAuth;
use indexmap::IndexSet;

struct Channels {
    allow_all: Vec<String>,
    submitted: Vec<String>,
}
impl<U: UnionReads, G: GrantSource, C: ToolsetCache> ServerUnion<'_, U, G, C> {
    pub async fn allowed_servers(
        &self,
        auth: Option<&UserAPIKeyAuth>,
        access: Option<ServerAccess>,
    ) -> Result<Vec<String>, UnionError> {
        if managed_agent_policy(auth).is_some() {
            let managed = self.grants.managed_servers(auth).await?;
            return Ok(self.bounded(
                managed
                    .into_iter()
                    .filter(|id| {
                        access
                            .as_ref()
                            .is_none_or(|given| given.server_ids.contains(id))
                    })
                    .collect(),
                auth,
            ));
        }
        let Some(caller) = Caller::read(auth) else {
            return Ok(Vec::new());
        };
        let explicit = caller.explicit_servers(auth);
        if explicit.is_some_and(|ids| ids.iter().any(|id| id == NO_MCP_SERVERS)) {
            return Ok(Vec::new());
        }
        let combined = self.guarded(auth, access, &caller).await;
        Ok(self.bounded(combined, auth))
    }

    async fn guarded(
        &self,
        auth: Option<&UserAPIKeyAuth>,
        access: Option<ServerAccess>,
        caller: &Caller,
    ) -> Vec<String> {
        let explicit_only = auth.is_some_and(|key| source_identity(key).mcp_explicit_grants_only);
        let channels = Channels {
            allow_all: self.registry.get_allow_all_keys_server_ids(),
            submitted: if caller.explicit_servers(auth).is_some() || explicit_only {
                Vec::new()
            } else {
                self.submitted_for(auth).await
            },
        };
        match self.combine(auth, access, &channels, caller).await {
            Ok(ids) => ids,
            Err(error) => {
                tracing::error!(%error, "Failed to get allowed MCP servers; team-level object_permission grants may be dropped. Falling back to global and submitted servers.");
                if explicit_only {
                    Vec::new()
                } else {
                    channels
                        .allow_all
                        .into_iter()
                        .chain(channels.submitted)
                        .collect::<IndexSet<_>>()
                        .into_iter()
                        .collect()
                }
            }
        }
    }

    async fn combine(
        &self,
        auth: Option<&UserAPIKeyAuth>,
        access: Option<ServerAccess>,
        channels: &Channels,
        caller: &Caller,
    ) -> Result<Vec<String>, UnionError> {
        let resolved = self.resolve(auth, access).await?;
        let mut combined: IndexSet<String> = ordered(self.registry, resolved.server_ids.clone())
            .into_iter()
            .collect();
        combined.extend(
            self.open_server_ids(auth, Some(&channels.allow_all), Some(&channels.submitted))
                .await,
        );
        if caller.user_id.is_none() && caller.user_role.is_none() && caller.api_key.is_none() {
            combined.extend(
                self.registry
                    .get_registry()
                    .iter()
                    .filter(|server| server.fields.auth_type == Some(MCPAuth::TruePassthrough))
                    .map(|server| server.fields.server_id.clone()),
            );
        }
        if self.settings.respects_scope
            && auth.is_some_and(|key| source_identity(key).via_virtual_key)
            && resolved.scope != AccessScope::Unscoped
        {
            combined.retain(|id| {
                !channels.allow_all.contains(id)
                    || resolved.server_ids.contains(id)
                    || (resolved.scope != AccessScope::Unresolved
                        && channels.submitted.contains(id))
            });
        }
        Ok(combined.into_iter().collect())
    }

    async fn resolve(
        &self,
        auth: Option<&UserAPIKeyAuth>,
        access: Option<ServerAccess>,
    ) -> Result<ServerAccess, UnionError> {
        if self.grants.admin_unscoped(auth).await? {
            Ok(ServerAccess {
                server_ids: self
                    .registry
                    .get_registry()
                    .iter()
                    .map(|server| server.fields.server_id.clone())
                    .collect(),
                scope: AccessScope::Unscoped,
            })
        } else {
            match access {
                Some(given) => Ok(given),
                None => self.grants.access(auth).await,
            }
        }
    }

    fn bounded(&self, ids: Vec<String>, auth: Option<&UserAPIKeyAuth>) -> Vec<String> {
        let scope = self.session_scope(auth);
        ids.into_iter()
            .filter(|id| scope.is_none_or(|resource| id == resource))
            .collect()
    }

    pub async fn allowed_tables(
        &self,
        auth: Option<&UserAPIKeyAuth>,
    ) -> Result<Vec<McpServerTable>, UnionError> {
        let mut tables = Vec::new();
        for id in self.allowed_servers(auth, None).await? {
            if let Some(server) = self.registry.server_by_id(&id, None) {
                tables.push(self.registry.server_table(server));
            } else {
                tracing::warn!("MCP Server {id} not found in registry");
            }
        }
        Ok(tables)
    }
}
