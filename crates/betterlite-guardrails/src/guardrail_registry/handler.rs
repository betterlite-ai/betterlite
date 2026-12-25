pub mod builder;
pub mod locked;
mod tests;

use std::sync::Arc;

use betterlite_config::loader::EnvironmentLookup;
use betterlite_config::sections::guardrail_params::records::{
    Guardrail, GuardrailDefinitionLocation,
};
use indexmap::IndexMap;

use self::builder::{BuiltGuardrail, GuardrailBuilder};
use super::build::GuardrailFactories;
use super::callback::{CallbackSpec, GuardrailCallback};
use super::integrations::compression_kind;
use super::stable_id::stable_guardrail_id;

#[derive(Debug, Clone, Copy, Default)]
pub struct HandlerSettings {
    pub strict_modes: bool,
    pub global_skip_tool_message: bool,
}

struct CallbackSlots {
    primary: Option<Arc<GuardrailCallback>>,
    siblings: Vec<Arc<GuardrailCallback>>,
}

// initialize_guardrail's early return for a held id, or the guardrail with its id set, still to build
pub enum Claim {
    Held(Guardrail),
    Build(Guardrail),
}

pub struct InMemoryGuardrailHandler {
    builder: Arc<GuardrailBuilder>,
    guardrails: IndexMap<String, Guardrail>,
    callbacks: IndexMap<String, CallbackSlots>,
    sources: IndexMap<String, GuardrailDefinitionLocation>,
}

impl InMemoryGuardrailHandler {
    #[must_use]
    pub fn new(
        factories: GuardrailFactories,
        env: Box<dyn EnvironmentLookup + Send + Sync>,
        settings: HandlerSettings,
    ) -> Self {
        Self {
            builder: Arc::new(GuardrailBuilder {
                factories,
                env,
                settings,
            }),
            guardrails: IndexMap::new(),
            callbacks: IndexMap::new(),
            sources: IndexMap::new(),
        }
    }

    // what a build reads, handed out so the build awaits with no registry guard held
    #[must_use]
    // ast-grep-ignore: no-one-line-functions
    pub fn builder(&self) -> Arc<GuardrailBuilder> {
        Arc::clone(&self.builder)
    }

    pub fn claim(
        &mut self,
        mut guardrail: Guardrail,
        source: GuardrailDefinitionLocation,
    ) -> Claim {
        let guardrail_id = guardrail
            .guardrail_id
            .clone()
            .filter(|id| !id.is_empty())
            .unwrap_or_else(|| {
                stable_guardrail_id(&guardrail.guardrail_name, &|candidate: &str| {
                    self.guardrails.contains_key(candidate)
                })
            });
        guardrail.guardrail_id = Some(guardrail_id.clone());
        if let Some(held) = self.guardrails.get(&guardrail_id).cloned() {
            // LiteLLM honors the caller's source even on the early-return path
            self.sources.insert(guardrail_id, source);
            return Claim::Held(held);
        }
        Claim::Build(guardrail)
    }

    // the write guard's half of a build: whatever the id holds by now is replaced, as remember always did
    pub fn install(&mut self, built: BuiltGuardrail) -> Guardrail {
        let BuiltGuardrail {
            guardrail_id,
            callbacks,
            guardrail,
            source,
        } = built;
        self.remember(guardrail_id, callbacks, guardrail.clone(), source);
        guardrail
    }

    // another task may have installed the id while this build awaited, and the held entry wins as at the claim
    pub fn install_unless_held(&mut self, built: BuiltGuardrail) -> Guardrail {
        match self.claim(built.guardrail.clone(), built.source) {
            Claim::Held(kept) => kept,
            Claim::Build(_fresh) => self.install(built),
        }
    }

    // update_in_memory_guardrail's path for unchanged params, which builds nothing
    pub fn store(
        &mut self,
        guardrail_id: &str,
        guardrail: Guardrail,
        source: GuardrailDefinitionLocation,
    ) {
        self.guardrails.insert(guardrail_id.to_owned(), guardrail);
        self.sources.insert(guardrail_id.to_owned(), source);
    }

    pub fn delete_in_memory_guardrail(&mut self, guardrail_id: &str) {
        self.sources.shift_remove(guardrail_id);
        drop(self.callbacks.shift_remove(guardrail_id));
        drop(self.guardrails.shift_remove(guardrail_id));
        if let Some(classes) = &self.builder.factories.classes {
            classes.remove(guardrail_id);
        }
    }

    #[must_use]
    // ast-grep-ignore: no-one-line-functions
    pub fn list_in_memory_guardrails(&self) -> Vec<Guardrail> {
        self.guardrails.values().cloned().collect()
    }

    #[must_use]
    // ast-grep-ignore: no-one-line-functions
    pub fn get_guardrail_by_id(&self, guardrail_id: &str) -> Option<&Guardrail> {
        self.guardrails.get(guardrail_id)
    }

    #[must_use]
    // ast-grep-ignore: no-one-line-functions
    pub fn get_source(&self, guardrail_id: &str) -> Option<GuardrailDefinitionLocation> {
        self.sources.get(guardrail_id).copied()
    }

    #[must_use]
    pub fn list_config_guardrails(&self) -> Vec<Guardrail> {
        self.guardrails
            .iter()
            .filter(|(id, _guardrail)| {
                self.sources.get(*id) == Some(&GuardrailDefinitionLocation::Config)
            })
            .map(|(_id, guardrail)| guardrail.clone())
            .collect()
    }

    #[must_use]
    pub fn get_config_guardrail_by_id(&self, guardrail_id: &str) -> Option<&Guardrail> {
        if self.sources.get(guardrail_id) != Some(&GuardrailDefinitionLocation::Config) {
            return None;
        }
        self.guardrails.get(guardrail_id)
    }

    pub fn guardrail_ids(&self) -> impl Iterator<Item = &str> {
        self.guardrails
            .values()
            .filter_map(|row| row.guardrail_id.as_deref())
    }

    pub fn all_callbacks(&self) -> impl Iterator<Item = &GuardrailCallback> {
        self.primary_callbacks()
            .chain(self.sibling_callbacks())
            .map(Arc::as_ref)
    }

    pub(crate) fn primary_callbacks(&self) -> impl Iterator<Item = &Arc<GuardrailCallback>> {
        self.callbacks
            .values()
            .filter_map(|slots| slots.primary.as_ref())
    }
    pub(crate) fn sibling_callbacks(&self) -> impl Iterator<Item = &Arc<GuardrailCallback>> {
        self.callbacks
            .values()
            .flat_map(|slots| slots.siblings.iter())
    }

    fn remember(
        &mut self,
        guardrail_id: String,
        callbacks: Vec<GuardrailCallback>,
        guardrail: Guardrail,
        source: GuardrailDefinitionLocation,
    ) {
        let mut remaining = callbacks.into_iter().map(Arc::new);
        let slots = CallbackSlots {
            primary: remaining.next(),
            siblings: remaining.collect(),
        };
        drop(self.guardrails.shift_remove(&guardrail_id));
        drop(self.callbacks.shift_remove(&guardrail_id));
        self.sources.shift_remove(&guardrail_id);
        self.guardrails.insert(guardrail_id.clone(), guardrail);
        self.callbacks.insert(guardrail_id.clone(), slots);
        self.sources.insert(guardrail_id, source);
    }
}

// the registry sets the kind itself, so no compression task has to
pub(super) fn mark_compression(callbacks: &mut [GuardrailCallback], provider: &str) {
    let Some(kind) = compression_kind(provider) else {
        return;
    };
    for callback in callbacks {
        callback.spec = CallbackSpec::Compression(kind);
    }
}
