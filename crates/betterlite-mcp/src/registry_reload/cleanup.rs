use std::collections::BTreeSet;
use std::future::Future;
use std::sync::{Arc, PoisonError};

use betterlite_http::user_url::validate::Resolve;
use indexmap::IndexMap;

use super::RegistryMutator;
use super::ports::{CacheInvalidator, ServerRows, ToolLister, ToolRegistrySink};
use super::{error::MutationError, hydrate::hydrate_config_servers};
use super::{owners::ToolOwnerInitialization as _, reload::RegistryReload as _};
use super::{prefix_owners::prefix_owners, registration::OpenApiRegistration as _};
use crate::config_loader::ports::{DcrHydrator, InstructionsCache};
use crate::discovery_slots::clock::Clock;
use crate::oauth_discovery::fetch::MetadataFetcher;
// ast-grep-ignore: no-long-names
use crate::server_build::warnings::warn_on_shared_identifier_prefixes as warn_prefixes;
use crate::server_build::{Decryptor, DeferredSlots, StdioPolicy};
use crate::server_record::MCPServer;
use crate::server_utils::prefixes::iter_known_server_prefixes;

type Servers = IndexMap<String, MCPServer>;

// LiteLLM's _cleanup_server_tool_routing_artifacts and _owned_mapping_values, on a trait because the workspace denies multiple_inherent_impl
pub trait ToolRoutingCleanup {
    fn reload_and_cleanup(&self) -> impl Future<Output = Result<(), MutationError>> + Send;

    fn register_specs(&self, staged: &mut Servers) -> impl Future<Output = bool> + Send;

    fn retire_stale(&self, previous: &Servers, registered: &Servers);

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
        self.instructions.clear();
        let rows = self.rows.find_active().await?;
        let previous = self.registry.read().await.db_servers.clone();
        let mut registered = self.stage_rows(&rows, &previous).await;
        let sink = self.tools.stage();
        let batch = RegistryMutator {
            tools: &sink,
            registry: Arc::clone(&self.registry),
            owners: Arc::clone(&self.owners),
            slots: Arc::clone(&self.slots),
            tasks: self.tasks.clone(),
            lister: Arc::clone(&self.lister),
            ..*self
        };
        let openapi_tools = batch.register_specs(&mut registered).await;
        let published: Vec<_> = registered.values().cloned().collect();
        let mut live = self.registry.write().await;
        self.retire_stale(&live.db_servers, &registered);
        self.tools.apply(sink);
        live.db_servers = registered;
        drop(live);
        warn_prefixes(&published);
        self.slots.reconcile(&published);
        self.slots.prime(&published);
        if openapi_tools {
            self.initialize_tool_owners();
        }
        self.warn_reload_sets(&published).await;
        hydrate_config_servers(&self.registry, self.dcr).await;
        Ok(())
    }

    async fn register_specs(&self, staged: &mut Servers) -> bool {
        let mut any = false;
        for id in staged.keys().cloned().collect::<Vec<_>>() {
            let used = prefix_owners(staged.values(), &id);
            let Some(server) = staged.get_mut(&id) else {
                continue;
            };
            self.tools.begin_server(&id);
            let result = match self.builder.assign_unique_short_prefix(server, &used) {
                Ok(()) => self.register_openapi_tools(server).await,
                Err(error) => Err(MutationError::from(error)),
            };
            match result {
                Ok(registered) => any |= registered,
                Err(error) => {
                    tracing::error!("Skipping MCP server {id} during DB reload: {error}");
                    staged.shift_remove(&id);
                }
            }
        }
        any
    }

    fn retire_stale(&self, previous: &Servers, registered: &Servers) {
        for (id, old) in previous {
            let replacement = registered.get(id);
            if replacement.is_none() {
                self.slots.invalidate_state(id);
            }
            if replacement != Some(old) || old.fields.spec_path.is_some() {
                self.cleanup_tool_routing_artifacts(old);
            }
        }
        for id in registered.keys().filter(|id| !previous.contains_key(*id)) {
            self.caches.invalidate_server(id);
        }
    }

    // LiteLLM's _cleanup_server_tool_routing_artifacts
    fn cleanup_tool_routing_artifacts(&self, server: &MCPServer) {
        self.caches.invalidate_server(&server.fields.server_id);
        let owned = self.owned_mapping_values(server);
        let mut owners = self.owners.write().unwrap_or_else(PoisonError::into_inner);
        owners
            .mapping
            .retain(|_tool_name, mapped| !owned.contains(&mapped.replace(' ', "_")));
        self.tools.retire(server, &mut owners);
    }

    // LiteLLM's _owned_mapping_values: every mapping value a tool of this server may carry
    fn owned_mapping_values(&self, server: &MCPServer) -> BTreeSet<String> {
        // iter_known_server_prefixes already drops empty prefixes, so no filter is needed here
        let mut owned: BTreeSet<String> =
            iter_known_server_prefixes(server, &self.builder.prefixes)
                .into_iter()
                .map(|prefix| prefix.replace(' ', "_"))
                .collect();
        let name = server.fields.name.replace(' ', "_");
        if !name.is_empty() {
            owned.insert(name);
        }
        owned
    }
}
