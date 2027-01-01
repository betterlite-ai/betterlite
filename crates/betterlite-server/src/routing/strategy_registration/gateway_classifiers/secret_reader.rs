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
use futures_util::FutureExt as _;
use secrecy::SecretString;
use tokio::time::Instant;

use super::super::adaptive::prepare;
use super::super::catalog::{Admission, CatalogError, strategy_model};
use super::super::{LiveStrategies, SECRET_WAIT, catalog_work};

const KEY: &str = "TYPESAFE_API_KEY";
const BASE: &str = "TYPESAFE_API_BASE";

impl LiveStrategies {
    pub(in crate::routing::strategy_registration) async fn prefetch(
        &self,
        classifier: Option<&Config>,
        deadline: Instant,
    ) -> Result<TypesafeSecrets, RegistrationError> {
        let Some(config) = classifier else {
            return Ok(TypesafeSecrets::default());
        };
        if config.deployment_name.is_some() || config.api_base.is_some() {
            return Ok(TypesafeSecrets::default());
        }
        snapshot(&self.secrets, config.api_key.is_none(), deadline)
            .await
            .map_err(|source| RegistrationError::Gateway {
                kind: ClassifierKind::Jev,
                source,
            })
    }
}

pub(in crate::routing::strategy_registration) fn secret_deadline() -> Instant {
    Instant::now()
        .checked_add(SECRET_WAIT)
        .unwrap_or_else(Instant::now)
}

#[derive(Default)]
pub(in crate::routing::strategy_registration) struct EditSecrets {
    current: TypesafeSecrets,
    deadline: Option<Instant>,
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
        live: &LiveStrategies,
        marker: &mut Marker,
        restore: bool,
    ) {
        let Marker::Complexity(declared) = marker else {
            return;
        };
        if !restore {
            declared.typesafe.clone_from(&self.current);
            return;
        }
        let Some(config) = &declared.jev else { return };
        if config.deployment_name.is_some() {
            return;
        }
        let read = live.prefetch(Some(config), self.deadline.unwrap_or_else(secret_deadline));
        let refreshed = match self.deadline {
            Some(_) => Some(live.runtime.block_on(read)),
            None => read.now_or_never(),
        };
        if let Some(Ok(values)) = refreshed
            && (config.api_key.is_some() || values.api_key.is_some())
        {
            declared.typesafe = values;
        } else {
            tracing::warn!(
                "JEV rollback could not refresh the connection, keeping its previous settings"
            );
            declared.typesafe.clone_from(&self.previous);
        }
    }
}

impl Admission {
    pub async fn prefetch(
        live: &LiveStrategies,
        published: &DeploymentCatalog,
        spec: &DeploymentSpec,
    ) -> Result<Self, CatalogError> {
        let (mut admission, index) = Self::edit(live, published, spec);
        let config = if let Some(position) = index {
            let owned = spec.clone();
            catalog_work(Some(live), move || classifier(position, &owned)).await??
        } else {
            None
        };
        let deadline = secret_deadline();
        admission.secrets.deadline = Some(deadline);
        admission.secrets.current = live.prefetch(config.as_ref(), deadline).await?;
        Ok(admission)
    }

    // The synchronous port can only use secrets that are immediately available.
    pub fn immediate(
        live: &LiveStrategies,
        published: &DeploymentCatalog,
        spec: &DeploymentSpec,
    ) -> Result<Option<Self>, CatalogError> {
        let (mut admission, index) = Self::edit(live, published, spec);
        if let Some(position) = index {
            let config = classifier(position, spec)?;
            let Some(values) = live
                .prefetch(config.as_ref(), secret_deadline())
                .now_or_never()
            else {
                return Ok(None);
            };
            admission.secrets.current = values?;
        }
        Ok(Some(admission))
    }

    fn edit(
        live: &LiveStrategies,
        published: &DeploymentCatalog,
        spec: &DeploymentSpec,
    ) -> (Self, Option<usize>) {
        let mut admission = Self::default();
        let replaced = spec.id().and_then(|id| published.id_index.get(id));
        if let Some(old) = replaced.and_then(|index| published.models.get(*index)) {
            if old == spec {
                return (admission, None);
            }
            admission.secrets.retain_previous(live, old);
        }
        let index = matches!(
            strategy_model(spec),
            Some((_, StrategyRouterKind::Complexity))
        )
        .then_some(replaced.copied().unwrap_or(published.models.len()));
        (admission, index)
    }
}

fn classifier(index: usize, spec: &DeploymentSpec) -> Result<Option<Config>, CatalogError> {
    let mut declared = prepare([(index, spec)], None)?.declared;
    let Some(Marker::Complexity(candidate)) = declared.markers.pop().map(|row| row.marker) else {
        return Ok(None);
    };
    Ok(candidate.jev)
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
