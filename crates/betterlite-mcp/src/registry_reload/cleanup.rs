use std::collections::BTreeSet;
use std::future::Future;
use std::sync::PoisonError;

use betterlite_http::user_url::validate::Resolve;

use super::RegistryMutator;
use super::error::MutationError;
use super::ports::{
    CacheInvalidator, Names, ServerNames, ServerRows, SharedToolOwners, ToolChange, ToolLister,
    ToolRegistrySink,
};
use super::reload::RegistryReload as _;
use crate::config_loader::ports::{DcrHydrator, InstructionsCache};
use crate::discovery_slots::clock::Clock;
use crate::oauth_discovery::fetch::MetadataFetcher;
use crate::registry::servers::ServerRegistry;
use crate::registry::tool_owner::ToolOwnerLookups as _;
use crate::server_build::{Decryptor, DeferredSlots, StdioPolicy};
use crate::server_record::MCPServer;
use crate::server_utils::prefixes::{PrefixPolicy, get_server_prefix, iter_known_server_prefixes};

// LiteLLM's _cleanup_server_tool_routing_artifacts and _owned_mapping_values, on a trait because the workspace denies multiple_inherent_impl
pub trait ToolRoutingCleanup {
    fn reload_and_cleanup(&self) -> impl Future<Output = Result<(), MutationError>> + Send;

    // Startup and periodic refresh still use the original public entry point.
    fn reload_and_prune_owners(&self) -> impl Future<Output = Result<(), MutationError>> + Send {
        self.reload_and_cleanup()
    }

    fn cleanup_tool_routing_artifacts(&self, server: &MCPServer);

    fn owned_mapping_values(&self, server: &MCPServer) -> BTreeSet<String>;
}

impl<D, F, S, R, C, Rows, H, L, T, I, X, U> ToolRoutingCleanup
    for RegistryMutator<'_, D, F, S, R, C, Rows, H, L, T, I, X, U>
where
    D: Decryptor,
    F: MetadataFetcher + 'static,
    S: StdioPolicy,
    R: DeferredSlots,
    C: Clock + Send + Sync + 'static,
    Rows: ServerRows,
    H: DcrHydrator,
    L: ToolLister + 'static,
    T: ToolRegistrySink,
    I: InstructionsCache,
    X: CacheInvalidator,
    U: Resolve,
{
    async fn reload_and_cleanup(&self) -> Result<(), MutationError> {
        let mut stale: BTreeSet<_> = self
            .registry
            .read()
            .await
            .db_servers
            .values()
            .flat_map(|server| self.owned_mapping_values(server))
            .collect();
        self.reload().await?;
        if stale.is_empty() {
            return Ok(());
        }
        // A live server can still use a name from the previous database snapshot.
        let live = self.registry.read().await;
        for server in live.get_registry() {
            for name in self.owned_mapping_values(server) {
                stale.remove(&name);
            }
        }
        if !stale.is_empty() {
            remove_tool_owners(&self.owners, &stale);
        }
        drop(live);
        Ok(())
    }

    // LiteLLM's _cleanup_server_tool_routing_artifacts
    fn cleanup_tool_routing_artifacts(&self, server: &MCPServer) {
        self.caches.invalidate_server(&server.fields.server_id);
        let prefix_root = get_server_prefix(server, &self.builder.prefixes).replace(' ', "_");
        let has_spec = server
            .fields
            .spec_path
            .as_deref()
            .is_some_and(|path| !path.is_empty());
        let prefix = (has_spec && !prefix_root.is_empty())
            .then(|| format!("{prefix_root}{}", self.builder.prefixes.separator));
        self.tools.publish_tools(
            ToolChange::Remove {
                id: server.fields.server_id.clone(),
                prefix,
                names: self.owned_mapping_values(server),
            },
            &self.owners,
        );
    }

    // LiteLLM's _owned_mapping_values: every mapping value a tool of this server may carry
    fn owned_mapping_values(&self, server: &MCPServer) -> BTreeSet<String> {
        known_names(server, &self.builder.prefixes)
    }
}

pub(super) fn server_names(servers: &ServerRegistry, policy: &PrefixPolicy) -> ServerNames {
    let resolved = servers.known_prefix_to_server(policy);
    let mut names = ServerNames::default();
    for (id, server) in &servers.config_servers {
        names.config.insert(
            id.clone(),
            Names {
                prefix: get_server_prefix(server, policy),
                known: known_names(server, policy),
            },
        );
    }
    for (id, server) in &servers.db_servers {
        let mut prefix = get_server_prefix(server, policy);
        // Dispatch resolves a shared alias to its first server. The ID still selects this row.
        if let Some(first) = resolved.get(&prefix.replace(' ', "_"))
            && first.fields.server_id != *id
        {
            prefix.clone_from(id);
        }
        names.database.insert(
            id.clone(),
            Names {
                prefix,
                known: known_names(server, policy),
            },
        );
    }
    names
}

fn known_names(server: &MCPServer, policy: &PrefixPolicy) -> BTreeSet<String> {
    let mut owned: BTreeSet<String> = iter_known_server_prefixes(server, policy)
        .into_iter()
        .map(|prefix| prefix.replace(' ', "_"))
        .collect();
    let name = server.fields.name.replace(' ', "_");
    if !name.is_empty() {
        owned.insert(name);
    }
    owned
}

fn remove_tool_owners(store: &SharedToolOwners, owned: &BTreeSet<String>) {
    let mut owners = store.write().unwrap_or_else(PoisonError::into_inner);
    owners
        .mapping
        .retain(|_tool_name, mapped| !owned.contains(&mapped.replace(' ', "_")));
}
