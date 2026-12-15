use std::collections::BTreeMap;
use std::iter;
use std::mem;
use std::sync::Arc;

use betterlite_guardrails::guardrail_registry::callback::{CallbackSpec, GuardrailCallback};
use betterlite_guardrails::guardrail_registry::handler::InMemoryGuardrailHandler;
use betterlite_guardrails::guardrail_registry::integrations::CompressionKind;
use betterlite_guardrails::guardrail_registry::rows::GuardrailRows;
use betterlite_guardrails::guardrail_startup::runtime::GuardrailRuntime;
use betterlite_guardrails::third_party_init_b::typesafe::initialize_typesafe;
use futures_util::future::BoxFuture;
use tokio::sync::RwLock;

use super::callback::LiveCallback;
use super::error::DispatchError;
use super::live::{Build, ClassPorts, LiveGuardrail};
use super::semantic::EmbedderSlot;
use crate::guardrails::callback_caps::traits::{ProxyCallback, ProxyCallbackSource};
use crate::guardrails::pipeline_executor::hooks::{RegisteredEntry, RegisteredGuardrails};

mod entry;
pub(super) mod pending;

use entry::Entry;
use pending::{BuildCallback, Pending};

type Cache = BTreeMap<String, Entry>;
struct LiveSource<R: GuardrailRows>(Arc<GuardrailClasses<R>>);
pub struct GuardrailClasses<R: GuardrailRows> {
    runtime: Arc<GuardrailRuntime<R>>,
    pub(super) ports: ClassPorts,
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
        let entries = self
            .resolved()
            .await
            .into_iter()
            .map(|callback| RegisteredEntry(callback))
            .collect();
        RegisteredGuardrails(entries)
    }
    #[must_use]
    pub async fn live(&self, id: &str) -> Option<Arc<LiveGuardrail>> {
        let (_, pending) = self
            .pending()
            .await
            .into_iter()
            .find(|(key, _group)| key == id)?;
        let callbacks = pending.resolve().await;
        Some(Arc::clone(&callbacks.first()?.live))
    }
    pub(super) async fn selected(&self, name: &str) -> Option<Arc<LiveCallback>> {
        for (_id, pending) in self.pending().await {
            if !pending.matches_name(name) {
                continue;
            }
            let callbacks = pending.resolve().await;
            if let Some(found) = callbacks
                .into_iter()
                .find(|callback| callback.base.settings.guardrail_name.as_deref() == Some(name))
            {
                return Some(found);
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
        let rows = handler.list_in_memory_guardrails();
        let mut siblings = handler.all_callbacks().skip(rows.len());
        let mut listed = Vec::with_capacity(rows.len());
        for (row, primary) in rows.into_iter().zip(handler.all_callbacks()) {
            let Some(id) = row.guardrail_id.clone() else {
                continue;
            };
            let entry = Entry::reconcile(
                old.remove(&id),
                row,
                primary,
                self.runtime.registry(),
                handler,
            );
            let group = iter::once(primary).chain(siblings.by_ref().take(entry.siblings));
            // Consume siblings even on a cache hit so the next row starts at its own group.
            let needs_build = entry.slot.current.get().is_none();
            let builds = group
                .filter(|_| needs_build)
                .map(|callback| self.prepare(callback, &entry))
                .collect();
            let pending = Pending {
                name: entry.row.guardrail_name.clone(),
                slot: Arc::clone(&entry.slot),
                builds,
            };
            cache.insert(id.clone(), entry);
            listed.push((id, pending));
        }
        listed
    }

    fn prepare<'ports>(
        &'ports self,
        callback: &GuardrailCallback,
        entry: &Entry,
    ) -> BuildCallback<'ports> {
        // TypeSafe's compression marker still builds its compactor from the resolved row.
        let build: Build<'ports> = if matches!(
            callback.spec,
            CallbackSpec::Compression(CompressionKind::Typesafe)
        ) {
            let row = &entry.row;
            let args = initialize_typesafe(&row.litellm_params, Some(&row.guardrail_name)).map(
                |mut args| {
                    args.api_key.clone_from(&entry.api_key);
                    args
                },
            );
            let settings = callback.base.clone();
            Box::pin(async move { self.ports.typesafe(&args?, settings) })
        } else {
            LiveGuardrail::build(callback, &self.ports)
        };
        let base = Arc::new(callback.base.clone());
        let token = self.ports.token.clone();
        let scoping = callback.scoping;
        Box::pin(async move {
            let live = Arc::new(build.await?);
            Ok(Arc::new(LiveCallback {
                live,
                base,
                token,
                scoping,
            }))
        })
    }

    async fn resolved(&self) -> Vec<Arc<LiveCallback>> {
        let mut primaries = Vec::new();
        let mut siblings = Vec::new();
        for (_id, pending) in self.pending().await {
            let mut callbacks = pending.resolve().await.into_iter();
            primaries.extend(callbacks.next());
            siblings.extend(callbacks);
        }
        primaries.extend(siblings);
        primaries
    }
}
impl<R: GuardrailRows + 'static> ProxyCallbackSource for LiveSource<R> {
    fn callbacks(&self) -> BoxFuture<'_, Vec<Arc<dyn ProxyCallback>>> {
        Box::pin(async {
            self.0
                .resolved()
                .await
                .into_iter()
                .map(|callback| -> Arc<dyn ProxyCallback> { callback })
                .collect()
        })
    }
}
