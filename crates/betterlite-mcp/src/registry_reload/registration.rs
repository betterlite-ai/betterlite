use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_db::mcp_stored_contracts::secret::StoredSecret;
use betterlite_http::user_url::validate::Resolve;
use betterlite_prompts::arguments::json::Object;
use secrecy::SecretString;

use super::RegistryMutator;
use super::cleanup::{ConfigOrigin, server_names};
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
use crate::registry::servers::ServerRegistry;
use crate::registry::tool_owner::ToolOwners;
use crate::server_build::{Decryptor, DeferredSlots, ServerBuilder, StdioPolicy};
use crate::server_record::{MCPServer, SecretCredential};
use crate::tool_registry::handler::LocalTool;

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
        let mut staged = self.staged.lock().unwrap_or_else(PoisonError::into_inner);
        staged.insert(name.to_owned(), tool);
    }

    // Both spellings follow the final prefix chosen at publication.
    fn set_tool_owner(&self, _: &str, _: &str) {}

    fn rebuild_tool_name_mapping(&self) {}
}

struct CacheSink<'cache, X> {
    inner: &'cache X,
}

impl<X> ServerDefinitionCaches for CacheSink<'_, X>
where
    X: CacheInvalidator,
{
    type Revision = ();

    // only the config load path invalidates through the loader; the reload invalidates in publish
    #[cfg_attr(test, mutants::skip)]
    fn invalidate(&self, _: &ServerRegistry, server_id: &str) {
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
        let staged = self.stage_spec(server).await;
        let held = self.registry.read().await;
        // An admin update or removal can win while the old spec is being fetched.
        if held.db_servers.get(&server.fields.server_id) != Some(server) {
            return staged.map(|_| false);
        }
        let id = server.fields.server_id.clone();
        let origin = ConfigOrigin::from_fields(&server.fields, Some(&server.fields.name));
        let store = self.tools.registrations();
        let mut latest = store.lock().unwrap_or_else(PoisonError::into_inner);
        latest.revision = Arc::default();
        let unchanged = staged.is_err() && latest.origins.get(&id) == Some(&origin);
        latest.origins.insert(id.clone(), origin);
        drop(latest);
        let (tools, result) = match staged {
            Ok(Some(handlers)) => (handlers, Ok(true)),
            Ok(None) => (ServerTools::new(), Ok(false)),
            Err(error) if unchanged => return Err(error),
            Err(error) => (ServerTools::new(), Err(error)),
        };
        let change = ToolChange::Install(id, tools, server_names(&held, &self.builder.prefixes));
        self.tools.publish_tools(change, &self.owners);
        drop(held);
        result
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
        let staged = sink.staged.into_inner();
        Ok(Some(staged.unwrap_or_else(PoisonError::into_inner)))
    }
}

pub(super) fn secret_map(raw: &BTreeMap<String, String>) -> BTreeMap<String, SecretCredential> {
    let mut headers = BTreeMap::new();
    for (name, value) in raw {
        let secret = StoredSecret(SecretString::from(value.as_str()));
        headers.insert(name.clone(), SecretCredential(secret));
    }
    headers
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Source {
    Config(String),
    Database(String),
}

#[derive(Default)]
pub(super) struct Visible {
    pub(super) tools: ServerTools,
    pub(super) exact: BTreeMap<String, String>,
    candidates: BTreeMap<(String, String), Arc<LocalTool>>,
    routes: BTreeMap<String, (Source, String)>,
    claims: BTreeMap<(String, Source), (String, bool)>,
    pub(super) known: BTreeSet<String>,
}

impl Visible {
    pub(super) fn include(&mut self, server: &ServerTools, source: &Source, label: (&str, &str)) {
        let (owner, prefix) = label;
        for (name, tool) in server {
            self.tools.insert(name.clone(), Arc::clone(tool));
            self.exact.insert(name.clone(), owner.to_owned());
            let bare = name.strip_prefix(prefix).unwrap_or(name);
            for spelling in [bare, name.as_str()] {
                let candidate = server.get(spelling).unwrap_or(tool);
                let key = (spelling.to_owned(), owner.to_owned());
                self.candidates.insert(key, Arc::clone(candidate));
                let claim = (spelling.to_owned(), source.clone());
                self.claims
                    .insert(claim, (owner.to_owned(), candidate.name == spelling));
                self.routes
                    .insert(spelling.to_owned(), (source.clone(), owner.to_owned()));
            }
        }
    }

    pub(super) fn update_routes(&self, prior: &Self, owners: &mut ToolOwners, config: bool) {
        let stale: BTreeSet<_> = prior.known.difference(&self.known).collect();
        owners
            .mapping
            .retain(|_, owner| !stale.contains(&owner.replace(' ', "_")));
        // Change labels together so a label swap cannot move the same mapping twice.
        let mut relabeled = BTreeMap::new();
        for (key, (prefix, old)) in &prior.claims {
            let name = &key.0;
            if owners.mapping.get(name) != Some(prefix) {
                continue;
            }
            if let Some((next, _)) = self.claims.get(key).filter(|(_, exact)| !old || *exact) {
                relabeled.insert(name.clone(), next.clone());
            } else {
                owners.mapping.remove(name);
            }
        }
        owners.mapping.extend(relabeled);
        for (name, (source, prefix)) in &self.routes {
            let prior_local = prior
                .routes
                .get(name)
                .is_some_and(|(_, old)| owners.mapping.get(name) == Some(old));
            let key = (name.clone(), source.clone());
            let fresh = prior.claims.get(&key).is_none_or(|(_, exact)| {
                !exact && self.claims.get(&key).is_some_and(|(_, current)| *current)
            });
            let entry = owners.mapping.entry(key.0);
            if fresh && (config || matches!(source, Source::Database(_)) || prior_local) {
                entry.insert_entry(prefix.clone());
            } else {
                entry.or_insert_with(|| prefix.clone());
            }
        }
    }

    pub(super) fn select_handlers(&mut self, owners: &mut ToolOwners) {
        // A full name can also be the bare spelling of another local operation.
        for (name, direct) in &mut self.exact {
            if let Some(owner) = owners.mapping.get(name)
                && owner != direct
                && let Some(candidate) = self.candidates.get(&(name.clone(), owner.clone()))
            {
                let mut tool = candidate.as_ref().clone();
                tool.name.clone_from(name);
                self.tools.insert(name.clone(), Arc::new(tool));
                direct.clone_from(owner);
            }
            owners.mapping.insert(name.clone(), direct.clone());
        }
    }
}
