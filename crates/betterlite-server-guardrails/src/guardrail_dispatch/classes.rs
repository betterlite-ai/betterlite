use std::collections::BTreeMap;
use std::mem;
use std::sync::Arc;

use betterlite_config::sections::guardrail_params::records::Guardrail;
use betterlite_guardrails::guardrail_initializers::presidio::initialize_presidio;
use betterlite_guardrails::guardrail_registry::callback::{CallbackSpec, GuardrailCallback};
use betterlite_guardrails::guardrail_registry::changed::params_changed;
use betterlite_guardrails::guardrail_registry::handler::InMemoryGuardrailHandler;
use betterlite_guardrails::guardrail_registry::integrations::CompressionKind;
use betterlite_guardrails::guardrail_registry::rows::GuardrailRows;
use betterlite_guardrails::guardrail_startup::runtime::GuardrailRuntime;
use betterlite_guardrails::third_party_init_b::typesafe::initialize_typesafe;
use futures_util::future::BoxFuture;
use tokio::sync::{OnceCell, RwLock};

use super::callback::LiveCallback;
use super::error::DispatchError;
use super::live::{Build, ClassPorts, LiveGuardrail};
use super::semantic::EmbedderSlot;
use crate::guardrails::callback_caps::traits::{ProxyCallback, ProxyCallbackSource};
use crate::guardrails::pipeline_executor::hooks::{RegisteredEntry, RegisteredGuardrails};

type Slot = Arc<OnceCell<Arc<LiveCallback>>>;
type Cache = BTreeMap<String, Entry>;
struct LiveSource<R: GuardrailRows>(Arc<GuardrailClasses<R>>);
struct Entry {
    row: Guardrail,
    primary: Slot,
    siblings: Vec<Slot>,
    fallback: Option<Box<Entry>>,
}
fn same_guardrail(entry: &Entry, row: &Guardrail) -> bool {
    if params_changed(Some(&entry.row), row).unwrap_or_else(|error| {
        tracing::error!(%error,"cannot compare guardrails, replacing instance");
        true
    }) || entry.row.guardrail_info != row.guardrail_info
    {
        return false;
    }
    let old_fields = entry.row.litellm_params.base.sent_fields();
    let new_fields = row.litellm_params.base.sent_fields();
    match (old_fields, new_fields) {
        (Ok(before), Ok(after)) => before == after,
        (Err(error), _) | (_, Err(error)) => {
            tracing::error!(%error,"cannot compare guardrails, replacing instance");
            false
        }
    }
}
impl Entry {
    fn reconcile(previous: Option<Self>, row: Guardrail, callback: &GuardrailCallback) -> Self {
        let candidate = match previous {
            Some(entry) if same_guardrail(&entry, &row) => return entry,
            other => other,
        };
        let prior = candidate.and_then(|mut entry| match entry.primary.get() {
            Some(_) => Some(entry),
            None => entry.fallback.take().map(|inner| *inner),
        });
        // Only Presidio expands into siblings. The handler exposes them after all primaries.
        let mut siblings = Vec::new();
        if matches!(callback.spec, CallbackSpec::Presidio(_)) {
            match initialize_presidio(&row.litellm_params, Some(&row.guardrail_name)) {
                Ok(roles) => {
                    siblings.extend(roles.iter().skip(1).map(|_role| Arc::new(OnceCell::new())));
                }
                Err(error) => tracing::error!(%error,"cannot recover Presidio roles"),
            }
        }
        Self {
            row,
            primary: Arc::new(OnceCell::new()),
            siblings,
            fallback: prior.map(Box::new),
        }
    }
}
enum Pending<'ports> {
    Ready(Arc<LiveCallback>),
    New {
        slot: Slot,
        prior: Option<Slot>,
        build: BoxFuture<'ports, Result<Arc<LiveCallback>, DispatchError>>,
        name: String,
    },
}
impl Pending<'_> {
    fn name(&self) -> Option<&str> {
        match self {
            Self::Ready(callback) => callback.base.settings.guardrail_name.as_deref(),
            Self::New { name, .. } => Some(name),
        }
    }
    async fn resolve(self) -> Option<Arc<LiveCallback>> {
        match self {
            Self::Ready(live) => Some(live),
            Self::New {
                slot,
                prior,
                build,
                name,
            } => {
                let attempted = slot.get_or_try_init(|| build).await;
                Self::settled(attempted, prior.as_ref(), &name)
            }
        }
    }
    fn settled(
        attempted: Result<&Arc<LiveCallback>, &DispatchError>,
        prior: Option<&Slot>,
        name: &str,
    ) -> Option<Arc<LiveCallback>> {
        match attempted {
            Ok(callback) => Some(Arc::clone(callback)),
            Err(error) => {
                tracing::error!(guardrail=%name,%error,"guardrail initialization failed");
                prior.and_then(|old| old.get().cloned())
            }
        }
    }
}
pub struct GuardrailClasses<R: GuardrailRows> {
    runtime: Arc<GuardrailRuntime<R>>,
    ports: ClassPorts,
    cache: RwLock<Cache>,
}
impl<R: GuardrailRows + 'static> GuardrailClasses<R> {
    pub fn new(
        runtime: Arc<GuardrailRuntime<R>>,
        ports: ClassPorts,
    ) -> Result<Self, DispatchError> {
        let handler = runtime.handler().try_read()?;
        for callback in handler.all_callbacks() {
            let name = callback.base.settings.guardrail_name.clone();
            drop(LiveGuardrail::plan(callback, &ports).map_err(|source| {
                DispatchError::Startup {
                    name: name.unwrap_or_default(),
                    source: Box::new(source),
                }
            })?);
        }
        drop(handler);
        Ok(Self {
            runtime,
            ports,
            cache: RwLock::default(),
        })
    }
    #[must_use]
    // ast-grep-ignore: no-one-line-functions - the task names GuardrailClasses::embedder so the lifespan can set the slot
    pub const fn embedder(&self) -> &EmbedderSlot {
        &self.ports.embedder
    }
    #[must_use]
    // ast-grep-ignore: no-one-line-functions - the task names GuardrailClasses::callbacks for add_guardrail_callbacks
    pub fn callbacks(self: &Arc<Self>) -> Arc<dyn ProxyCallbackSource> {
        Arc::new(LiveSource(Arc::clone(self)))
    }
    #[must_use]
    pub async fn pipeline(&self) -> RegisteredGuardrails {
        let mut entries = Vec::new();
        for (_, pending) in self.pending().await {
            if let Some(callback) = pending.resolve().await {
                entries.push(RegisteredEntry(callback));
            }
        }
        RegisteredGuardrails(entries)
    }
    #[must_use]
    pub async fn live(&self, id: &str) -> Option<Arc<LiveGuardrail>> {
        let pending = self.pending().await;
        let found = pending.into_iter().find(|(key, _)| key == id)?.1;
        let callback = found.resolve().await?;
        Some(Arc::clone(&callback.live))
    }
    pub(super) async fn selected(&self, name: &str) -> Option<Arc<LiveCallback>> {
        for (_, pending) in self.pending().await {
            if pending.name() != Some(name) {
                continue;
            }
            if let Some(callback) = pending.resolve().await {
                return Some(callback);
            }
        }
        None
    }
    #[must_use]
    // ast-grep-ignore: no-padded-one-line-functions - the task names GuardrailClasses::by_name for B3682 get_initialized_guardrail_callback
    pub async fn by_name(&self, name: &str) -> Option<Arc<LiveGuardrail>> {
        let callback = self.selected(name).await?;
        Some(Arc::clone(&callback.live))
    }
    async fn pending(&self) -> Vec<(String, Pending<'_>)> {
        loop {
            let handler = self.runtime.handler().read().await;
            if let Ok(mut cache) = self.cache.try_write() {
                return self.snapshot(&handler, &mut cache);
            }
            drop(handler);
            drop(self.cache.read().await);
        }
    }
    fn snapshot<'ports>(
        &'ports self,
        handler: &InMemoryGuardrailHandler,
        cache: &mut Cache,
    ) -> Vec<(String, Pending<'ports>)> {
        let mut old = mem::take(cache);
        let mut callbacks = handler.all_callbacks();
        let mut listed = Vec::new();
        let mut siblings = Vec::new();
        for row in handler.list_in_memory_guardrails() {
            let Some(callback) = callbacks.next() else {
                break;
            };
            let Some(id) = row.guardrail_id.clone() else {
                continue;
            };
            let mut entry = Entry::reconcile(old.remove(&id), row, callback);
            let siblings_ready = entry.siblings.iter().all(|slot| slot.get().is_some());
            if entry.primary.get().is_some() && siblings_ready {
                entry.fallback = None;
            }
            let prior = entry.fallback.as_deref();
            let prior_primary = prior.map(|prior_entry| Arc::clone(&prior_entry.primary));
            let prior_siblings = prior.map_or_else(Vec::new, |source| source.siblings.clone());
            let primary = Arc::clone(&entry.primary);
            let prepared = self.prepare(callback, &entry.row, primary, prior_primary);
            listed.push((id.clone(), prepared));
            for (index, sibling_slot) in entry.siblings.iter().enumerate() {
                let old_sibling = prior_siblings.get(index).cloned();
                siblings.push((id.clone(), Arc::clone(sibling_slot), old_sibling));
            }
            cache.insert(id, entry);
        }
        for ((id, slot, prior), callback) in siblings.into_iter().zip(callbacks) {
            if let Some(entry) = cache.get(&id) {
                listed.push((id, self.prepare(callback, &entry.row, slot, prior)));
            }
        }
        listed
    }
    fn prepare<'ports>(
        &'ports self,
        callback: &GuardrailCallback,
        row: &Guardrail,
        slot: Slot,
        prior: Option<Slot>,
    ) -> Pending<'ports> {
        if let Some(ready) = slot.get() {
            return Pending::Ready(Arc::clone(ready));
        }
        let name = row.guardrail_name.clone();
        // TypeSafe's compression marker still builds its compactor from the resolved row.
        let build: Build<'ports> = if matches!(
            callback.spec,
            CallbackSpec::Compression(CompressionKind::Typesafe)
        ) {
            let args = initialize_typesafe(&row.litellm_params, Some(&name));
            let settings = callback.base.clone();
            Box::pin(async move { self.ports.typesafe(&args?, settings) })
        } else {
            LiveGuardrail::build(callback, &self.ports)
        };
        let base = Arc::new(callback.base.clone());
        let token = self.ports.token.clone();
        let scoping = callback.scoping;
        Pending::New {
            slot,
            prior,
            name,
            build: Box::pin(async move {
                let live = Arc::new(build.await?);
                Ok(Arc::new(LiveCallback {
                    live,
                    base,
                    token,
                    scoping,
                }))
            }),
        }
    }
    async fn resolved_callbacks(&self) -> Vec<Arc<dyn ProxyCallback>> {
        let mut listed: Vec<Arc<dyn ProxyCallback>> = Vec::new();
        for (_, pending) in self.pending().await {
            if let Some(callback) = pending.resolve().await {
                listed.push(callback);
            }
        }
        listed
    }
}
impl<R: GuardrailRows + 'static> ProxyCallbackSource for LiveSource<R> {
    fn callbacks(&self) -> BoxFuture<'_, Vec<Arc<dyn ProxyCallback>>> {
        Box::pin(self.0.resolved_callbacks())
    }
}
