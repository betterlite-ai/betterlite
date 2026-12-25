use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use super::callback::LiveCallback;
use super::decisions::DecisionsSlot;
use super::live::LiveGuardrail;
use super::ports::{ClassPorts, CustomCodeHosts};
use super::router_kinds::completion::CompletionSlot;
use super::semantic::EmbedderSlot;
use crate::guardrails::callback_caps::traits::{ProxyCallback, ProxyCallbackSource};
use crate::guardrails::pipeline_executor::hooks::{RegisteredEntry, RegisteredGuardrails};
use betterlite_config::sections::guardrail_params::records::Guardrail;
use betterlite_guardrails::guardrail_registry::callback::GuardrailCallback;
use betterlite_guardrails::guardrail_registry::classes::{ClassBuildError, ClassBuilder};
use betterlite_guardrails::guardrail_registry::integrations::PRESIDIO;
use betterlite_guardrails::guardrail_registry::rows::GuardrailRows;
use betterlite_guardrails::guardrail_startup::runtime::GuardrailRuntime;
use betterlite_guardrails::hook_registry::wire::{
    CUSTOM_CODE, LITELLM_CONTENT_FILTER, SEMANTIC_GUARD,
};
use futures_util::future::BoxFuture;
use tokio::runtime::{Handle, RuntimeFlavor};
use tokio::task::block_in_place;

type Group = Vec<Arc<LiveCallback>>;

pub struct ClassStore {
    pub(super) ports: ClassPorts,
    groups: Mutex<BTreeMap<String, Group>>,
}

impl ClassStore {
    #[must_use]
    pub const fn new(ports: ClassPorts) -> Self {
        Self {
            ports,
            groups: Mutex::new(BTreeMap::new()),
        }
    }

    fn construct(&self, callbacks: &[GuardrailCallback]) -> Result<Group, ClassBuildError> {
        let mut group = Vec::with_capacity(callbacks.len());
        for callback in callbacks {
            let live = LiveGuardrail::build(callback, &self.ports)?;
            group.push(Arc::new(self.ports.live_callback(
                live,
                callback.base.clone(),
                callback.scoping,
            )));
        }
        Ok(group)
    }
}

impl ClassBuilder for ClassStore {
    fn build(
        &self,
        guardrail: &Guardrail,
        callbacks: &[GuardrailCallback],
    ) -> Result<(), ClassBuildError> {
        let id = guardrail
            .guardrail_id
            .as_ref()
            .ok_or(ClassBuildError::MissingId)?;
        let provider = guardrail.litellm_params.guardrail.as_str();
        let group = if matches!(
            provider,
            PRESIDIO | SEMANTIC_GUARD | LITELLM_CONTENT_FILTER | CUSTOM_CODE
        ) && Handle::try_current()
            .is_ok_and(|handle| handle.runtime_flavor() == RuntimeFlavor::MultiThread)
        {
            // Tokio hands off the server worker before the synchronous registry transaction reads files.
            let _tracked = self.ports.client.tracker.token();
            block_in_place(|| self.construct(callbacks))?
        } else {
            self.construct(callbacks)?
        };
        // Publish the primary and every sibling together after the last constructor succeeds.
        self.groups
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id.clone(), group);
        Ok(())
    }

    fn remove(&self, guardrail_id: &str) {
        drop(
            self.groups
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(guardrail_id),
        );
    }
}

struct LiveSource<R: GuardrailRows>(Arc<GuardrailClasses<R>>);

pub struct GuardrailClasses<R: GuardrailRows> {
    runtime: Arc<GuardrailRuntime<R>>,
    pub(super) store: Arc<ClassStore>,
}

#[derive(Clone, Copy)]
enum Lookup<'key> {
    Id(&'key str),
    Name(&'key str),
    All,
}

impl<R: GuardrailRows + 'static> GuardrailClasses<R> {
    #[must_use]
    // ast-grep-ignore: no-one-line-functions - B8666 names this infallible constructor for the lifespan.
    pub const fn new(runtime: Arc<GuardrailRuntime<R>>, store: Arc<ClassStore>) -> Self {
        Self { runtime, store }
    }

    #[must_use]
    // ast-grep-ignore: no-one-line-functions - the task names GuardrailClasses::embedder so the lifespan can set the slot
    pub fn embedder(&self) -> &EmbedderSlot {
        &self.store.ports.embedder
    }

    #[must_use]
    // ast-grep-ignore: no-one-line-functions - the task names GuardrailClasses::completion so B8790's start can set the slot
    pub fn completion(&self) -> &CompletionSlot {
        &self.store.ports.completion
    }

    #[must_use]
    // ast-grep-ignore: no-one-line-functions - the task names GuardrailClasses::decisions so B10603's start can set the slot
    pub fn decisions(&self) -> &DecisionsSlot {
        &self.store.ports.decisions
    }

    #[must_use]
    // ast-grep-ignore: no-one-line-functions - B107 builds the legacy Lakera and Aporia callbacks over the same ports as the held classes
    pub fn ports(&self) -> &ClassPorts {
        &self.store.ports
    }

    #[must_use]
    // ast-grep-ignore: no-one-line-functions - the task names GuardrailClasses::custom_code so B8668 mounts the test route over the held guardrails' host
    pub fn custom_code(&self) -> &CustomCodeHosts {
        &self.store.ports.custom_code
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
        let group = self.registered(Lookup::Id(id)).await;
        let callback = group.first()?;
        if ready(callback).await {
            return Some(Arc::clone(&callback.live));
        }
        None
    }

    pub(super) async fn selected(&self, name: &str) -> Option<Arc<LiveCallback>> {
        for callback in self.registered(Lookup::Name(name)).await {
            if ready(&callback).await {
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

    async fn registered(&self, lookup: Lookup<'_>) -> Group {
        let handler = self.runtime.handler().read().await;
        let groups = self
            .store
            .groups
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Lookup::Id(id) = lookup {
            return groups.get(id).cloned().unwrap_or_default();
        }
        if let Lookup::Name(name) = lookup
            && self
                .runtime
                .registry()
                .get_initialized_guardrail_callback(&handler, name)
                .is_none()
        {
            return Vec::new();
        }
        let mut primaries = Vec::new();
        let mut siblings = Vec::new();
        for id in handler.guardrail_ids() {
            let Some((primary, others)) = groups.get(id).and_then(|group| group.split_first())
            else {
                continue;
            };
            primaries.push(Arc::clone(primary));
            siblings.extend_from_slice(others);
        }
        drop(groups);
        drop(handler);
        primaries.extend(siblings);
        if let Lookup::Name(name) = lookup {
            primaries
                .retain(|callback| callback.base.settings.guardrail_name.as_deref() == Some(name));
        }
        primaries
    }

    async fn resolved(&self) -> Group {
        let mut listed = Vec::new();
        for callback in self.registered(Lookup::All).await {
            if ready(&callback).await {
                listed.push(callback);
            }
        }
        listed
    }
}

async fn ready(callback: &LiveCallback) -> bool {
    let LiveGuardrail::SemanticGuard(guard) = callback.live.as_ref() else {
        return true;
    };
    if let Err(error) = guard.0.router.embedded().await {
        let name = callback
            .base
            .settings
            .guardrail_name
            .as_deref()
            .unwrap_or_default();
        tracing::error!(guardrail = %name, %error, "guardrail initialization failed");
        return false;
    }
    true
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
