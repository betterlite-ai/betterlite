use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_http::user_url::validate::Resolve;
use betterlite_prompts::arguments::json::Object;
use indexmap::IndexMap;

use super::RegistryMutator;
use super::cleanup::server_names;
use super::error::MutationError;
use super::ports::{
    CacheInvalidator, ServerRows, ServerTools, ToolChange, ToolLister, ToolRegistrySink,
};
use crate::config_loader::loader::ConfigLoader;
use crate::config_loader::ports::{
    DcrHydrator, InstructionsCache, OpenApiToolSink, ServerDefinitionCaches,
};
use crate::discovery_slots::clock::Clock;
use crate::oauth_discovery::fetch::MetadataFetcher;
use crate::openapi_tools::tool::OpenApiToolConfig;
use crate::registry::tool_owner::ToolOwners;
use crate::server_build::{Decryptor, DeferredSlots, ServerBuilder, StdioPolicy};
use crate::server_record::MCPServer;
use crate::tool_registry::handler::LocalTool;
use crate::tool_registry::registry::ToolRegistry;

// LiteLLM registers with initialize_mapping=False, so the caller runs the mapping rebuild itself
struct RegistrationSink<'sink, T> {
    inner: &'sink T,
    staged: Mutex<ServerTools>,
}

impl<T> OpenApiToolSink for RegistrationSink<'_, T>
where
    T: ToolRegistrySink,
{
    fn register_tool(
        &self,
        name: &str,
        description: &str,
        input_schema: Object,
        config: OpenApiToolConfig,
    ) {
        let tool = self.inner.prepare(name, description, input_schema, config);
        self.staged
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .tools
            .insert(name.to_owned(), tool);
    }

    fn set_tool_owner(&self, tool_name: &str, _server_prefix: &str) {
        self.staged
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .routes
            .insert(tool_name.to_owned());
    }

    fn rebuild_tool_name_mapping(&self) {}
}

struct CacheSink<'cache, X> {
    inner: &'cache X,
}

impl<X> ServerDefinitionCaches for CacheSink<'_, X>
where
    X: CacheInvalidator,
{
    // only the config load path invalidates through the loader; the reload invalidates in publish
    #[cfg_attr(test, mutants::skip)]
    fn invalidate(&self, server_id: &str) {
        self.inner.invalidate_server(server_id);
    }
}

// LiteLLM's _maybe_register_openapi_tools, on a trait because the workspace denies multiple_inherent_impl
pub(super) trait OpenApiRegistration {
    fn stage_spec(
        &self,
        server: &MCPServer,
    ) -> impl Future<Output = Result<Option<ServerTools>, MutationError>> + Send;

    fn register_openapi_tools(
        &self,
        server: &MCPServer,
    ) -> impl Future<Output = Result<bool, MutationError>> + Send;
}

impl<D, F, S, R, C, Rows, H, L, T, I, X, U> OpenApiRegistration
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
    // true when a spec was registered
    async fn register_openapi_tools(&self, server: &MCPServer) -> Result<bool, MutationError> {
        let staged = self.stage_spec(server).await?;
        let has_spec = staged.is_some();
        let held = self.registry.read().await;
        // An admin update or removal can win while the old spec is being fetched.
        if held.db_servers.get(&server.fields.server_id) != Some(server) {
            return Ok(false);
        }
        let policy = &self.builder.prefixes;
        self.tools.publish_tools(
            ToolChange::Install(
                server.fields.server_id.clone(),
                staged.unwrap_or_default(),
                server_names(&held, policy),
            ),
            &self.owners,
        );
        drop(held);
        Ok(has_spec)
    }

    async fn stage_spec(&self, server: &MCPServer) -> Result<Option<ServerTools>, MutationError> {
        if server.fields.spec_path.as_deref().is_none_or(str::is_empty) {
            return Ok(None);
        }
        let sink = RegistrationSink {
            inner: self.tools,
            staged: Mutex::default(),
        };
        let cache_sink = CacheSink { inner: self.caches };
        // reborrow the builder at this call's lifetime, the one ConfigLoader ties its fields to
        let builder = ServerBuilder {
            decryptor: self.builder.decryptor,
            env_cipher: self.builder.env_cipher,
            fetcher: self.builder.fetcher,
            settings: self.builder.settings,
            stdio: self.builder.stdio,
            slots: self.builder.slots,
            prefixes: self.builder.prefixes.clone(),
        };
        let loader = ConfigLoader {
            builder: &builder,
            slots: &self.slots,
            registry: Arc::clone(&self.registry),
            dcr: self.dcr,
            tools: &sink,
            instructions: self.instructions,
            caches: &cache_sink,
            spec_fetcher: self.spec_fetcher,
            client: self.client,
            id_jag_gap: None,
        };
        loader.maybe_register_openapi_tools(server).await?;
        Ok(Some(
            sink.staged
                .into_inner()
                .unwrap_or_else(PoisonError::into_inner),
        ))
    }
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Source {
    Config(String),
    Database(String),
}

#[derive(Default)]
pub(super) struct Visible {
    pub(super) tools: IndexMap<String, Arc<LocalTool>>,
    routes: BTreeMap<String, (Source, String)>,
    claims: BTreeSet<(String, Source, String)>,
    pub(super) known: BTreeSet<String>,
}

impl Visible {
    pub(super) fn include(&mut self, server: &ServerTools, source: &Source, owner: &str) {
        for (name, tool) in &server.tools {
            self.tools.insert(name.clone(), Arc::clone(tool));
        }
        for name in &server.routes {
            self.claims
                .insert((name.clone(), source.clone(), owner.to_owned()));
            self.routes
                .insert(name.clone(), (source.clone(), owner.to_owned()));
        }
    }

    pub(super) fn update_routes(self, previous: &Self, owners: &mut ToolOwners, configuring: bool) {
        let stale: BTreeSet<_> = previous.known.difference(&self.known).collect();
        owners
            .mapping
            .retain(|_, owner| !stale.contains(&owner.replace(' ', "_")));
        for (name, _, prefix) in previous.claims.difference(&self.claims) {
            if owners.mapping.get(name) == Some(prefix) {
                owners.mapping.remove(name);
            }
        }
        // Revealing an existing config server only fills gaps left by the override.
        for (name, (source, prefix)) in self.routes {
            let new_claim = (configuring || matches!(source, Source::Database(_)))
                && !previous
                    .claims
                    .contains(&(name.clone(), source, prefix.clone()));
            if new_claim {
                owners.mapping.insert(name, prefix);
            } else {
                owners.mapping.entry(name).or_insert(prefix);
            }
        }
    }

    pub(super) fn update_handlers(
        &self,
        previous: &IndexMap<String, Arc<LocalTool>>,
        registry: &ToolRegistry,
    ) {
        for name in previous.keys() {
            if !self.tools.contains_key(name) {
                remove_exact(registry, name);
            }
        }
        for (name, tool) in &self.tools {
            if previous.get(name).is_some_and(|old| Arc::ptr_eq(old, tool)) {
                continue;
            }
            install(registry, tool);
        }
    }
}

fn install(registry: &ToolRegistry, tool: &LocalTool) {
    registry.register_tool(
        &tool.name,
        &tool.description,
        tool.input_schema.clone(),
        Arc::clone(&tool.handler),
    );
}

fn remove_exact(registry: &ToolRegistry, name: &str) {
    // ToolRegistry only removes prefixes. A longer operation can share the entire deleted name.
    let neighbors = registry.list_tools(Some(name));
    let _removed = registry.unregister_tools_with_prefix(name);
    for other in neighbors {
        if other.name != name {
            install(registry, &other);
        }
    }
}
