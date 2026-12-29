use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::mem;
use std::sync::{Arc, PoisonError};

use betterlite_http::user_url::validate::Resolve;
use indexmap::IndexMap;
use tokio::sync::RwLock;

use super::RegistryMutator;
use super::error::MutationError;
use super::ports::{
    CacheInvalidator, Names, ServerNames, ServerRows, ServerTools, SharedRegistrations,
    SharedToolOwners, StagedTools, ToolChange, ToolLister, ToolRegistrySink,
};
use super::prefix_owners::prefix_owners;
use super::registration::{Source, Visible};
use super::reload::RegistryReload as _;
use crate::config_loader::ports::{DcrHydrator, InstructionsCache};
use crate::discovery_slots::clock::Clock;
use crate::oauth_discovery::fetch::MetadataFetcher;
use crate::registry::servers::{ServerRegistry, SharedRegistry};
use crate::registry::tool_owner::ToolOwners;
use crate::server_build::{Decryptor, DeferredSlots, StdioPolicy};
use crate::server_oauth::unresolved::requires_discovery;
use crate::server_record::MCPServer;
use crate::server_utils::names::add_server_prefix_to_name;
use crate::server_utils::prefixes::{PrefixPolicy, get_server_prefix, iter_known_server_prefixes};
use crate::tool_registry::registry::ToolRegistry;

// LiteLLM's _cleanup_server_tool_routing_artifacts and _owned_mapping_values, on a trait because the workspace denies multiple_inherent_impl
pub trait ToolRoutingCleanup {
    fn reload_and_prune_owners(&self) -> impl Future<Output = Result<(), MutationError>> + Send;

    fn install_config(
        &self,
        live: &mut ServerRegistry,
        staged: IndexMap<String, MCPServer>,
        specs: StagedTools,
    ) -> Result<(), MutationError>;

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
    async fn reload_and_prune_owners(&self) -> Result<(), MutationError> {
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

    fn install_config(
        &self,
        live: &mut ServerRegistry,
        mut staged: IndexMap<String, MCPServer>,
        mut specs: StagedTools,
    ) -> Result<(), MutationError> {
        staged.retain(|id, _| specs.contains_key(id));
        let servers = live.config_servers.values().chain(live.db_servers.values());
        let mut used = prefix_owners(servers, "");
        for (id, server) in &mut staged {
            let Some(old) = server.fields.short_prefix.take() else {
                continue;
            };
            self.builder.assign_unique_short_prefix(server, &used)?;
            let prefix = get_server_prefix(server, &self.builder.prefixes);
            used.insert(prefix.clone(), id.clone());
            if prefix == old {
                continue;
            }
            let tools = specs.entry(id.clone()).or_default();
            for (name, mut tool) in mem::take(tools) {
                let updated = name.replacen(&old, &prefix, 1);
                Arc::make_mut(&mut tool).name.clone_from(&updated);
                tools.insert(updated, tool);
            }
        }
        for (id, server) in &staged {
            if live.db_servers.contains_key(id) {
                continue;
            }
            self.caches.invalidate_server(id);
            let fields = &server.fields;
            let deferred =
                requires_discovery(fields.url.as_deref(), fields.issuer_is_anchored, server);
            self.slots.set_deferred(id, deferred);
            drop(self.slots.prime_one(server));
        }
        live.config_servers.extend(staged);
        let names = server_names(live, &self.builder.prefixes);
        self.tools
            .publish_tools(ToolChange::Configure(specs, names), &self.owners);
        Ok(())
    }

    // LiteLLM's _cleanup_server_tool_routing_artifacts
    fn cleanup_tool_routing_artifacts(&self, server: &MCPServer) {
        self.caches.invalidate_server(&server.fields.server_id);
        let id = server.fields.server_id.clone();
        let names = self.owned_mapping_values(server);
        self.tools
            .publish_tools(ToolChange::Remove { id, names }, &self.owners);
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

pub async fn config_snapshot(registry: &SharedRegistry) -> SharedRegistry {
    let live = registry.read().await;
    Arc::new(RwLock::new(ServerRegistry {
        config_servers: live.config_servers.clone(),
        db_servers: live.db_servers.clone(),
        settings: live.settings.clone(),
    }))
}

pub async fn take_config(
    registry: &SharedRegistry,
    specs: &StagedTools,
) -> IndexMap<String, MCPServer> {
    let mut held = registry.write().await;
    specs
        .keys()
        .filter_map(|id| held.config_servers.swap_remove_entry(id))
        .collect()
}

pub(super) fn server_names(servers: &ServerRegistry, policy: &PrefixPolicy) -> ServerNames {
    let names = |(id, server): (&String, &MCPServer)| {
        let prefix = get_server_prefix(server, policy);
        let values = Names {
            prefixes: iter_known_server_prefixes(server, policy),
            tool_prefix: add_server_prefix_to_name("", &prefix, &policy.separator),
            name: server.fields.name.replace(' ', "_"),
        };
        (id.clone(), values)
    };
    ServerNames {
        config: servers.config_servers.iter().map(names).collect(),
        database: servers.db_servers.iter().map(names).collect(),
    }
}

fn remove_tool_owners(store: &SharedToolOwners, owned: &BTreeSet<String>) {
    let mut owners = store.write().unwrap_or_else(PoisonError::into_inner);
    owners
        .mapping
        .retain(|_tool_name, mapped| !owned.contains(&mapped.replace(' ', "_")));
}

pub(super) fn reserve_reload(store: &SharedRegistrations) -> Arc<()> {
    let mut held = store.lock().unwrap_or_else(PoisonError::into_inner);
    held.revision = Arc::default();
    Arc::clone(&held.revision)
}

#[derive(Default)]
pub struct Registrations {
    pub revision: Arc<()>,
    pub exact: BTreeMap<String, String>,
    pub installed: ServerTools,
    pub configured: StagedTools,
    pub database: StagedTools,
    pub names: ServerNames,
}

impl Registrations {
    pub fn publish(&mut self, change: ToolChange, tools: &ToolRegistry, owners: &mut ToolOwners) {
        let mut previous = self.visible();
        let configuring = matches!(change, ToolChange::Configure(_, _));
        match change {
            ToolChange::Configure(specs, names) => {
                self.configured.extend(specs);
                self.names = names;
            }
            ToolChange::Reload(staged, names) => {
                self.database = staged;
                self.names = names;
            }
            ToolChange::Install(id, spec, names) => {
                self.revision = Arc::default();
                self.database.shift_remove(&id);
                self.database.insert(id, spec);
                self.names = names;
            }
            ToolChange::Remove { id, names } => {
                self.revision = Arc::default();
                previous.known.extend(names);
                self.database.shift_remove(&id);
                self.names.database.shift_remove(&id);
            }
        }
        let mut current = self.visible();
        current.update_routes(&previous, owners, configuring);
        current.select_handlers(owners);
        tools.reconcile_tools(&self.installed, &current.tools);
        self.installed = current.tools;
        self.exact = current.exact;
    }

    fn visible(&self) -> Visible {
        let mut visible = Visible::default();
        let resolved = self.names.resolve(&mut visible.known);
        for (id, tools) in &self.configured {
            if !self.names.database.contains_key(id)
                && let Some(&label) = resolved.get(id)
            {
                visible.include(tools, &Source::Config(id.clone()), label);
            }
        }
        for (id, tools) in &self.database {
            if let Some(&label) = resolved.get(id) {
                visible.include(tools, &Source::Database(id.clone()), label);
            }
        }
        visible
    }
}

impl ServerNames {
    fn resolve(&self, known: &mut BTreeSet<String>) -> BTreeMap<String, (&str, &str)> {
        // ServerRegistry overlays rows by ID, then lookup gives each prefix to its first server.
        let mut live: IndexMap<_, _> = self.config.iter().collect();
        live.extend(&self.database);
        let mut resolved = BTreeMap::new();
        let mut claimed = BTreeSet::new();
        for (id, names) in live {
            let free = names
                .prefixes
                .iter()
                .find(|value| !claimed.contains(&value.replace(' ', "_")));
            if let Some(prefix) = free {
                resolved.insert(id.clone(), (prefix.as_str(), names.tool_prefix.as_str()));
            } else {
                tracing::warn!("No unambiguous MCP tool owner for {id}");
            }
            claimed.extend(names.prefixes.iter().map(|value| value.replace(' ', "_")));
            if !names.name.is_empty() {
                known.insert(names.name.clone());
            }
        }
        known.extend(claimed);
        resolved
    }
}
