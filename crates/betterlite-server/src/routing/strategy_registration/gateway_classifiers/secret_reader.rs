use betterlite_config::sections::jev_classifier::Config;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::router_predicates::kinds::deployment_tags;
use betterlite_router::strategy_registration::complexity::gateway::{
    GatewayError, TypesafeSecrets,
};
use betterlite_router::strategy_registration::declarations::Marker;
use betterlite_router::strategy_registration::error::RegistrationError;
use betterlite_router::strategy_router_kind::StrategyRouterKind;
use betterlite_router::tier_definitions::checks::ClassifierKind;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::SecretString;
use tokio::time::Instant;

use super::super::adaptive::prepare;
use super::super::catalog::{Admission, CatalogError, strategy_model};
use super::super::{LiveStrategies, SECRET_WAIT};

const KEY: &str = "TYPESAFE_API_KEY";
const BASE: &str = "TYPESAFE_API_BASE";

impl LiveStrategies {
    pub(in crate::routing::strategy_registration) async fn prefetch(
        &self,
        classifier: Option<&Config>,
    ) -> Result<TypesafeSecrets, RegistrationError> {
        let Some(config) = classifier else {
            return Ok(TypesafeSecrets::default());
        };
        if config.deployment_name.is_some() || config.api_base.is_some() {
            return Ok(TypesafeSecrets::default());
        }
        let deadline = Instant::now()
            .checked_add(SECRET_WAIT)
            .unwrap_or_else(Instant::now);
        snapshot(&self.secrets, config.api_key.is_none(), deadline)
            .await
            .map_err(|source| RegistrationError::Gateway {
                kind: ClassifierKind::Jev,
                source,
            })
    }
}

#[derive(Default)]
pub(in crate::routing::strategy_registration) struct EditSecrets {
    current: TypesafeSecrets,
    previous: TypesafeSecrets,
}

impl EditSecrets {
    fn retain_previous(&mut self, live: &LiveStrategies, old: &DeploymentSpec) {
        if let Some((_, StrategyRouterKind::Complexity)) = strategy_model(old) {
            let tags = deployment_tags(&old.to_json());
            let current = live.registration.published.load();
            let entries = current.complexity.entries.get(&old.model_name);
            if let Some(entry) = entries.and_then(|rows| rows.iter().find(|row| row.tags == tags)) {
                self.previous.clone_from(&entry.strategy.typesafe);
            }
        }
    }

    pub(in crate::routing::strategy_registration) fn apply(
        &self,
        marker: &mut Marker,
        restore: bool,
    ) {
        if let Marker::Complexity(declared) = marker {
            declared.typesafe.clone_from(if restore {
                &self.previous
            } else {
                &self.current
            });
        }
    }
}

impl Admission {
    pub async fn prefetch(
        live: &LiveStrategies,
        published: &DeploymentCatalog,
        spec: &DeploymentSpec,
    ) -> Result<Self, CatalogError> {
        let mut admission = Self::default();
        let replaced = spec.id().and_then(|id| published.id_index.get(id));
        if let Some(old) = replaced.and_then(|index| published.models.get(*index)) {
            if old == spec {
                return Ok(admission);
            }
            admission.secrets.retain_previous(live, old);
        }
        if let Some((_, StrategyRouterKind::Complexity)) = strategy_model(spec) {
            let index = replaced.copied().unwrap_or(published.models.len());
            let declared = prepare([(index, spec)], None)?.declared;
            if let Some(Marker::Complexity(candidate)) =
                declared.markers.last().map(|row| &row.marker)
            {
                admission.secrets.current = live.prefetch(candidate.jev.as_ref()).await?;
            }
        }
        Ok(admission)
    }
}

pub(crate) async fn snapshot(
    secrets: &LiveSecrets,
    read_key: bool,
    deadline: Instant,
) -> Result<TypesafeSecrets, GatewayError> {
    let mut values = TypesafeSecrets::default();
    if read_key {
        values.api_key = read(secrets, KEY, deadline).await?;
        if values.api_key.is_none() {
            return Ok(values);
        }
    }
    values.api_base = read(secrets, BASE, deadline).await?;
    Ok(values)
}

async fn read(
    secrets: &LiveSecrets,
    name: &'static str,
    deadline: Instant,
) -> Result<Option<SecretString>, GatewayError> {
    if Instant::now() >= deadline {
        return Err(GatewayError::SecretExpired { name });
    }
    secrets
        .secret_str_until(name, deadline)
        .await
        .map_err(|source| GatewayError::SecretWait { name, source })?
        .map_err(|source| GatewayError::Secret { name, source })
}
