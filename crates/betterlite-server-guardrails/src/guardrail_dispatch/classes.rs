use std::collections::BTreeMap;
use std::mem;
use std::sync::Arc;

use betterlite_config::sections::guardrail_params::records::Guardrail;
use betterlite_guardrails::guardrail_deployment::markers::PreCallToken;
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
use uuid::Uuid;

use super::callback::LiveCallback;
use super::error::DispatchError;
use super::live::{Build, ClassPorts, LiveGuardrail};
use super::semantic::EmbedderSlot;
use crate::guardrails::callback_caps::traits::{ProxyCallback, ProxyCallbackSource};

use crate::guardrails::pipeline_executor::hooks::{RegisteredEntry, RegisteredGuardrails};

type Slot = Arc<OnceCell<Arc<LiveCallback>>>;
type Cache = BTreeMap<String, Entry>;

struct Entry {
    row: Guardrail,
    primary: Slot,
    siblings: Vec<Slot>,
}

impl Entry {
    fn reconcile(previous: Option<Self>, row: Guardrail, callback: &GuardrailCallback) -> Self {
        if let Some(entry) = previous
            && !params_changed(Some(&entry.row), &row).unwrap_or_else(|error| {
                tracing::error!(%error,"cannot compare guardrails, replacing instance");
                true
            })
            && entry.row.guardrail_info == row.guardrail_info
        {
            return entry;
        }
        // Only Presidio expands into siblings. The handler exposes them after all primaries.
        let mut siblings = Vec::new();
        if matches!(callback.spec, CallbackSpec::Presidio(_)) {
            match initialize_presidio(&row.litellm_params, Some(&row.guardrail_name)) {
                Ok(roles) => {
                    siblings.extend(roles.iter().skip(1).map(|_role| Arc::new(OnceCell::new())))
                }
                Err(error) => tracing::error!(%error,"cannot recover Presidio roles"),
            }
        }
        Self {
            row,
            primary: Arc::new(OnceCell::new()),
            siblings,
        }
    }
}

enum Pending<'ports> {
    Ready(Arc<LiveCallback>),
    New {
        slot: Slot,
        build: BoxFuture<'ports, Result<Arc<LiveCallback>, DispatchError>>,
        name: String,
    },
}

impl Pending<'_> {
    async fn resolve(self) -> Option<Arc<LiveCallback>> {
        match self {
            Self::Ready(live) => Some(live),
            Self::New { slot, build, name } => match slot.get_or_try_init(|| build).await {
                Ok(callback) => Some(Arc::clone(callback)),
                Err(error) => {
                    tracing::error!(guardrail=%name,%error,"guardrail initialization failed");
                    None
                }
            },
        }
    }
}

pub struct GuardrailClasses<R: GuardrailRows> {
    runtime: Arc<GuardrailRuntime<R>>,
    ports: ClassPorts,
    token: PreCallToken,
    cache: RwLock<Cache>,
}

impl<R: GuardrailRows + 'static> GuardrailClasses<R> {
    #[must_use]
    pub fn new(
        runtime: Arc<GuardrailRuntime<R>>,
        ports: ClassPorts,
    ) -> Result<Self, DispatchError> {
        let handler = runtime.handler().try_read()?;
        for callback in handler.all_callbacks() {
            drop(LiveGuardrail::plan(callback, &ports).map_err(|source| {
                DispatchError::Startup {
                    name: callback
                        .base
                        .settings
                        .guardrail_name
                        .clone()
                        .unwrap_or_default(),
                    source: Box::new(source),
                }
            })?);
        }
        drop(handler);
        Ok(Self {
            runtime,
            ports,
            cache: RwLock::default(),
            token: PreCallToken(Uuid::new_v4().simple().to_string()),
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
        Arc::<Self>::clone(self)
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
        let pending = self
            .pending()
            .await
            .into_iter()
            .find(|(key, _)| key == id)?
            .1;
        pending
            .resolve()
            .await
            .map(|callback| Arc::clone(&callback.live))
    }

    #[must_use]
    pub async fn by_name(&self, name: &str) -> Option<Arc<LiveGuardrail>> {
        let id = {
            let handler = self.runtime.handler().read().await;
            let callback = self
                .runtime
                .registry()
                .get_initialized_guardrail_callback(&handler, name)?;
            handler
                .list_in_memory_guardrails()
                .into_iter()
                .find(|row| {
                    Some(&row.guardrail_name) == callback.base.settings.guardrail_name.as_ref()
                })?
                .guardrail_id?
        };
        let live = self.live(&id).await?;
        let handler = self.runtime.handler().read().await;
        handler
            .get_guardrail_by_id(&id)
            .filter(|row| row.guardrail_name == name)
            .map(|_row| live)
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
            let entry = Entry::reconcile(old.remove(&id), row, callback);
            listed.push((
                id.clone(),
                self.prepare(callback, &entry.row, Arc::clone(&entry.primary)),
            ));
            siblings.extend(
                entry
                    .siblings
                    .iter()
                    .map(|slot| (id.clone(), Arc::clone(slot))),
            );
            cache.insert(id, entry);
        }
        for ((id, slot), callback) in siblings.into_iter().zip(callbacks) {
            if let Some(entry) = cache.get(&id) {
                listed.push((id, self.prepare(callback, &entry.row, slot)));
            }
        }
        listed
    }

    fn prepare<'ports>(
        &'ports self,
        callback: &GuardrailCallback,
        row: &Guardrail,
        slot: Slot,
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
        let scoping = callback.scoping;
        let token = self.token.clone();
        Pending::New {
            slot,
            name,
            build: Box::pin(async move {
                let live = Arc::new(build.await?);
                Ok(Arc::new(LiveCallback {
                    live,
                    base,
                    scoping,
                    token,
                }))
            }),
        }
    }

    async fn resolved_callbacks(&self) -> Vec<Arc<dyn ProxyCallback>> {
        let mut listed: Vec<Arc<dyn ProxyCallback>> = Vec::new();
        for (_, pending) in self.pending().await {
            let Some(callback) = pending.resolve().await else {
                continue;
            };
            listed.push(callback);
        }
        listed
    }
}

impl<R: GuardrailRows + 'static> ProxyCallbackSource for GuardrailClasses<R> {
    fn callbacks(&self) -> BoxFuture<'_, Vec<Arc<dyn ProxyCallback>>> {
        Box::pin(self.resolved_callbacks())
    }
}
