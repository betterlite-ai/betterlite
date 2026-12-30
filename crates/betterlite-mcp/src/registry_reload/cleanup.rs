use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::sync::{Arc, PoisonError};

use betterlite_db::mcp_stored_contracts::MCPAuth;
use betterlite_http::user_url::validate::Resolve;
use indexmap::IndexMap;

use super::RegistryMutator;
use super::error::MutationError;
use super::ports::{
    CacheInvalidator, Names, ServerNames, ServerRows, ServerTools, SharedRegistrations,
    SharedToolOwners, StagedTools, ToolChange, ToolLister, ToolRegistrySink,
};
use super::registration::{Source, Visible, secret_map};
use super::reload::RegistryReload as _;
use crate::config_loader::checks::assigned_alias;
use crate::config_loader::config::McpServerConfig;
use crate::config_loader::ports::{DcrHydrator, InstructionsCache};
use crate::discovery_slots::clock::Clock;
use crate::oauth_discovery::fetch::MetadataFetcher;
use crate::registry::servers::ServerRegistry;
use crate::registry::tool_owner::ToolOwners;
use crate::server_build::{Decryptor, DeferredSlots, StdioPolicy};
use crate::server_oauth::basics::blank_to_none;
use crate::server_record::{MCPServer, SecretCredential, ServerFields};
use crate::server_utils::names::add_server_prefix_to_name;
use crate::server_utils::prefixes::{PrefixPolicy, get_server_prefix, iter_known_server_prefixes};
use crate::tool_registry::registry::ToolRegistry;

// LiteLLM's _cleanup_server_tool_routing_artifacts and _owned_mapping_values, on a trait because the workspace denies multiple_inherent_impl
pub trait ToolRoutingCleanup {
    fn reload_and_prune_owners(&self) -> impl Future<Output = Result<(), MutationError>> + Send;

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

#[must_use]
pub fn server_names(servers: &ServerRegistry, policy: &PrefixPolicy) -> ServerNames {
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
    pub origins: IndexMap<String, ConfigOrigin>,
    pub names: ServerNames,
}

impl Registrations {
    pub fn publish(&mut self, change: ToolChange, tools: &ToolRegistry, owners: &mut ToolOwners) {
        let mut previous = self.visible();
        let configuring = matches!(change, ToolChange::Configure(..) | ToolChange::Stage(..));
        match change {
            ToolChange::RetireConfig(id) => {
                self.configured.entry(id).and_modify(ServerTools::clear);
            }
            ToolChange::Configure(specs, names) => {
                self.configured.extend(specs);
                self.names = names;
            }
            ToolChange::Stage(specs) => self.configured.extend(specs),
            ToolChange::Names(names) => self.names = names,
            ToolChange::Reload(staged, names) => {
                self.database = staged;
                self.names = names;
            }
            ToolChange::Install(id, spec, names) => {
                self.database.shift_remove(&id);
                self.database.insert(id, spec);
                self.names = names;
            }
            ToolChange::Remove { id, names } => {
                self.revision = Arc::default();
                previous.known.extend(names);
                self.database.shift_remove(&id);
                self.origins.shift_remove(&id);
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
        for id in self.names.config.keys() {
            if !self.names.database.contains_key(id)
                && let Some(&label) = resolved.get(id)
                && let Some(tools) = self.configured.get(id)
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

#[derive(PartialEq)]
pub struct ConfigOrigin {
    server_name: Option<String>,
    label: Option<String>,
    url: String,
    spec: Option<String>,
    auth: Option<MCPAuth>,
    token: Option<SecretCredential>,
    token_header: Option<String>,
    headers: Option<BTreeMap<String, SecretCredential>>,
}

impl ConfigOrigin {
    #[must_use]
    pub fn from_config(
        config: &IndexMap<String, McpServerConfig>,
        aliases: Option<&IndexMap<String, String>>,
    ) -> Vec<Arc<Self>> {
        let mut origins = Vec::with_capacity(config.len());
        for (name, entry) in config {
            let auth = entry.authentication_token.as_ref();
            let token = auth.or(entry.auth_value.as_ref());
            origins.push(Arc::new(Self {
                server_name: Some(name.clone()),
                label: assigned_alias(name, entry, aliases),
                url: entry.url.clone().unwrap_or_default(),
                spec: entry.spec_path.clone(),
                auth: entry.auth_type,
                token: token.cloned().map(SecretCredential),
                token_header: blank_to_none(entry.upstream_token_header.as_deref())
                    .map(str::to_owned),
                headers: entry.static_headers.as_ref().map(secret_map),
            }));
        }
        origins
    }

    pub(super) fn collect_db(rows: &IndexMap<String, MCPServer>) -> IndexMap<String, Self> {
        IndexMap::from_iter(rows.iter().map(|(id, row)| {
            let origin = Self::from_fields(&row.fields, Some(&row.fields.name));
            (id.clone(), origin)
        }))
    }

    pub(super) fn from_fields(fields: &ServerFields, label: Option<&str>) -> Self {
        Self {
            server_name: fields.server_name.clone(),
            label: label.map(str::to_owned),
            url: fields.url.clone().unwrap_or_default(),
            spec: fields.spec_path.clone(),
            auth: fields.auth_type,
            token: fields.authentication_token.clone(),
            token_header: fields.upstream_token_header.clone(),
            headers: fields.static_headers.as_ref().map(secret_map),
        }
    }

    #[must_use]
    pub fn installed<'reg>(&self, held: &'reg ServerRegistry, id: &str) -> Option<&'reg MCPServer> {
        held.config_servers.get(id).filter(|server| {
            server.fields.url.is_some()
                && *self == Self::from_fields(&server.fields, server.fields.alias.as_deref())
        })
    }
}
