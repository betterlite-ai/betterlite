use betterlite_config::sections::guardrail_params::records::{
    Guardrail, GuardrailDefinitionLocation,
};
use tokio::sync::RwLock;

use super::super::changed::params_changed;
use super::super::error::RegistryError;
use super::{Claim, InMemoryGuardrailHandler};

// A build awaits secret reads, so each step takes the registry guard only for its sync part.
pub async fn initialize_guardrail(
    handler: &RwLock<InMemoryGuardrailHandler>,
    guardrail: Guardrail,
    source: GuardrailDefinitionLocation,
) -> Result<Guardrail, RegistryError> {
    let (builder, unbuilt) = {
        let mut registry = handler.write().await;
        match registry.claim(guardrail, source) {
            Claim::Held(kept) => return Ok(kept),
            Claim::Build(pending) => (registry.builder(), pending),
        }
    };
    let built = builder.build(unbuilt, source).await?;
    Ok(handler.write().await.install_unless_held(built))
}

pub async fn update_in_memory_guardrail(
    handler: &RwLock<InMemoryGuardrailHandler>,
    guardrail_id: &str,
    mut guardrail: Guardrail,
    source: GuardrailDefinitionLocation,
) -> Result<(), RegistryError> {
    guardrail.guardrail_id = Some(guardrail_id.to_owned());
    let changed = params_changed(
        handler.read().await.get_guardrail_by_id(guardrail_id),
        &guardrail,
    )?;
    if changed {
        reinitialize_guardrail(handler, &guardrail, source).await?;
        return Ok(());
    }
    handler.write().await.store(guardrail_id, guardrail, source);
    Ok(())
}

pub async fn reinitialize_guardrail(
    handler: &RwLock<InMemoryGuardrailHandler>,
    guardrail: &Guardrail,
    source: GuardrailDefinitionLocation,
) -> Result<Option<Guardrail>, RegistryError> {
    let Some(held_id) = guardrail.guardrail_id.clone().filter(|id| !id.is_empty()) else {
        tracing::error!("Cannot reinitialize guardrail without guardrail_id");
        return Ok(None);
    };
    let (builder, previous, previous_source) = {
        let registry = handler.read().await;
        (
            registry.builder(),
            registry.get_guardrail_by_id(&held_id).cloned(),
            registry.get_source(&held_id).unwrap_or(source),
        )
    };
    let error = match builder.build(guardrail.clone(), source).await {
        Ok(built) => return Ok(Some(handler.write().await.install(built))),
        Err(error) => error,
    };
    if let Some(previous_guardrail) = previous {
        tracing::error!(
            guardrail_id = %held_id,
            %error,
            "Reinitializing guardrail with updated params failed; restoring the previous configuration"
        );
        match builder.build(previous_guardrail, previous_source).await {
            Ok(restored) => drop(handler.write().await.install(restored)),
            Err(restore) => tracing::error!(
                guardrail_id = %held_id,
                %restore,
                "Restoring previous guardrail also failed"
            ),
        }
    }
    Err(RegistryError::InitFailed {
        source: Box::new(error),
    })
}
