pub mod pending_classifier;
mod tests;

use betterlite_config::types::Config;
use betterlite_router::semantic_router::service::RouteEmbedder;
use betterlite_router::strategy_registration::StrategyRegistration;
use betterlite_router::strategy_registration::declarations::{Marker, declarations};
use betterlite_router::strategy_registration::error::RegistrationError;

use self::pending_classifier::pending_classifier;

// the startup strategy pass; a router whose classifier cannot call its model stays unregistered and answers as before
pub fn register_configured<E>(
    registration: &StrategyRegistration<E>,
    config: &Config,
) -> Result<(), RegistrationError>
where
    E: RouteEmbedder + 'static,
{
    let declared = declarations(config)?;
    for deployment in &declared.markers {
        if let Marker::Complexity(complexity) = &deployment.marker
            && let Some(kind) = pending_classifier(complexity)
        {
            tracing::warn!(
                model_name = %deployment.key.model_name,
                classifier_type = %kind.name(),
                "complexity router not registered: its classifier has no production completion yet"
            );
            continue;
        }
        drop(registration.upsert(None, deployment, &declared.facts)?);
    }
    registration.finalize_adaptive(&declared.markers, &declared.facts)
}
