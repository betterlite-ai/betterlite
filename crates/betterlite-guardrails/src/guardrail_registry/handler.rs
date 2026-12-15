use std::sync::Arc;

use betterlite_config::loader::EnvironmentLookup;
use betterlite_config::sections::guardrail_params::records::{
    Guardrail, GuardrailDefinitionLocation,
};
use indexmap::IndexMap;

use super::build::GuardrailFactories;
use super::callback::{CallbackSpec, GuardrailCallback};
use super::changed::params_changed;
use super::classes::ClassBuildError;
use super::env::resolve_env;
use super::error::RegistryError;
use super::integrations::compression_kind;
use super::scoping::configure_scoping;
use super::stable_id::stable_guardrail_id;
use crate::hook_registry::wire::SEMANTIC_GUARD;
use crate::semantic_guard_hook::init::SemanticGuardInitError;

#[derive(Debug, Clone, Copy, Default)]
pub struct HandlerSettings {
    pub strict_modes: bool,
    pub global_skip_tool_message: bool,
}

struct CallbackSlots {
    primary: Option<Arc<GuardrailCallback>>,
    siblings: Vec<Arc<GuardrailCallback>>,
}

pub struct InMemoryGuardrailHandler {
    factories: GuardrailFactories,
    env: Box<dyn EnvironmentLookup + Send + Sync>,
    settings: HandlerSettings,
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
            factories,
            env,
            settings,
            guardrails: IndexMap::new(),
            callbacks: IndexMap::new(),
            sources: IndexMap::new(),
        }
    }

    pub fn initialize_guardrail(
        &mut self,
        mut guardrail: Guardrail,
        source: GuardrailDefinitionLocation,
    ) -> Result<Guardrail, RegistryError> {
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
            return Ok(held);
        }
        self.build_guardrail(guardrail, source)
    }

    fn build_guardrail(
        &mut self,
        mut guardrail: Guardrail,
        source: GuardrailDefinitionLocation,
    ) -> Result<Guardrail, RegistryError> {
        let guardrail_id = guardrail.guardrail_id.take().unwrap_or_default();
        resolve_env(&mut guardrail.litellm_params, self.env.as_ref());
        let mut callbacks = self.build_callbacks(&guardrail, source)?;
        let parsed = Guardrail {
            guardrail_id: Some(guardrail_id.clone()),
            policy_template: None,
            created_at: None,
            updated_at: None,
            team_id: None,
            ..guardrail
        };
        if let Some(classes) = &self.factories.classes {
            classes.build(&parsed, &callbacks).map_err(|error| {
                tracing::error!(
                    guardrail = %parsed.guardrail_name,
                    %error,
                    "guardrail initialization failed"
                );
                RegistryError::Class(Box::new(error))
            })?;
        }
        // Class construction needs the original TypeSafe arguments before the registry stores its marker.
        mark_compression(&mut callbacks, parsed.litellm_params.guardrail.as_str());
        self.remember(guardrail_id, callbacks, parsed.clone(), source);
        Ok(parsed)
    }

    pub fn update_in_memory_guardrail(
        &mut self,
        guardrail_id: &str,
        mut guardrail: Guardrail,
        source: GuardrailDefinitionLocation,
    ) -> Result<(), RegistryError> {
        guardrail.guardrail_id = Some(guardrail_id.to_owned());
        let existing = self.guardrails.get(guardrail_id);
        if params_changed(existing, &guardrail)? {
            self.reinitialize_guardrail(&guardrail, source)?;
            return Ok(());
        }
        self.guardrails.insert(guardrail_id.to_owned(), guardrail);
        self.sources.insert(guardrail_id.to_owned(), source);
        Ok(())
    }

    pub fn reinitialize_guardrail(
        &mut self,
        guardrail: &Guardrail,
        source: GuardrailDefinitionLocation,
    ) -> Result<Option<Guardrail>, RegistryError> {
        let guardrail_id = guardrail.guardrail_id.clone().filter(|id| !id.is_empty());
        let Some(held_id) = guardrail_id else {
            tracing::error!("Cannot reinitialize guardrail without guardrail_id");
            return Ok(None);
        };
        let previous_source = self.sources.get(&held_id).copied().unwrap_or(source);
        let previous = self.guardrails.get(&held_id).cloned();
        match self.build_guardrail(guardrail.clone(), source) {
            Ok(initialized) => Ok(Some(initialized)),
            Err(error) => {
                self.restore_guardrail(&held_id, previous, previous_source, &error);
                Err(RegistryError::InitFailed {
                    source: Box::new(error),
                })
            }
        }
    }

    pub fn delete_in_memory_guardrail(&mut self, guardrail_id: &str) {
        self.sources.shift_remove(guardrail_id);
        drop(self.callbacks.shift_remove(guardrail_id));
        drop(self.guardrails.shift_remove(guardrail_id));
        if let Some(classes) = &self.factories.classes {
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

    fn build_callbacks(
        &self,
        guardrail: &Guardrail,
        source: GuardrailDefinitionLocation,
    ) -> Result<Vec<GuardrailCallback>, RegistryError> {
        let params = &guardrail.litellm_params;
        let kind = params.guardrail.as_str();
        // Only startup supplies llm_router, even when the process already has an embedder.
        if source == GuardrailDefinitionLocation::Db && kind == SEMANTIC_GUARD {
            let error = ClassBuildError::Semantic(SemanticGuardInitError::MissingRouter);
            return Err(RegistryError::Class(Box::new(error)));
        }
        let mut callbacks = self.factories.build(
            kind,
            params,
            &guardrail.guardrail_name,
            self.settings.strict_modes,
        )?;
        for callback in &mut callbacks {
            configure_scoping(
                callback,
                &guardrail.guardrail_name,
                params,
                self.settings.global_skip_tool_message,
            )?;
        }
        Ok(callbacks)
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

    fn restore_guardrail(
        &mut self,
        guardrail_id: &str,
        previous: Option<Guardrail>,
        previous_source: GuardrailDefinitionLocation,
        error: &RegistryError,
    ) {
        let Some(previous_guardrail) = previous else {
            return;
        };
        tracing::error!(
            %guardrail_id,
            %error,
            "Reinitializing guardrail with updated params failed; restoring the previous configuration"
        );
        if let Err(restore) = self.build_guardrail(previous_guardrail, previous_source) {
            tracing::error!(%guardrail_id, %restore, "Restoring previous guardrail also failed");
        }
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
