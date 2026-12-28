use betterlite_config::sections::guardrail_params::records::{
    Guardrail, GuardrailDefinitionLocation,
};
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;

use super::super::build::GuardrailFactories;
use super::super::callback::GuardrailCallback;
use super::super::classes::ClassBuildError;
use super::super::env::resolve_references;
use super::super::error::RegistryError;
use super::super::scoping::configure_scoping;
use super::{HandlerSettings, mark_compression};
use crate::hook_registry::wire::SEMANTIC_GUARD;
use crate::semantic_guard_hook::init::SemanticGuardInitError;

// what a build only reads, so it runs while other tasks read and write the registry
pub struct GuardrailBuilder {
    pub(super) factories: GuardrailFactories,
    pub(super) secrets: LiveSecrets,
    pub(super) settings: HandlerSettings,
}

// a guardrail whose callbacks and classes are built, waiting for the write guard's install
pub struct BuiltGuardrail {
    pub(super) guardrail_id: String,
    pub(super) callbacks: Vec<GuardrailCallback>,
    pub(super) guardrail: Guardrail,
    pub(super) source: GuardrailDefinitionLocation,
}

impl GuardrailBuilder {
    pub async fn build(
        &self,
        mut guardrail: Guardrail,
        source: GuardrailDefinitionLocation,
    ) -> Result<BuiltGuardrail, RegistryError> {
        let guardrail_id = guardrail.guardrail_id.take().unwrap_or_default();
        resolve_references(&mut guardrail.litellm_params, &self.secrets).await?;
        let mut callbacks = self.build_callbacks(&guardrail, source).await?;
        let parsed = Guardrail {
            guardrail_id: Some(guardrail_id.clone()),
            policy_template: None,
            created_at: None,
            updated_at: None,
            team_id: None,
            ..guardrail
        };
        if let Some(classes) = &self.factories.classes {
            classes.build(&parsed, &callbacks).await.map_err(|error| {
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
        Ok(BuiltGuardrail {
            guardrail_id,
            callbacks,
            guardrail: parsed,
            source,
        })
    }

    async fn build_callbacks(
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
        let mut callbacks = self
            .factories
            .build(
                kind,
                params,
                &guardrail.guardrail_name,
                self.settings.strict_modes,
            )
            .await?;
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
}
