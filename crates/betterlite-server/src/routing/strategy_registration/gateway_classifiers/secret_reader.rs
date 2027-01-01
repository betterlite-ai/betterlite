use std::sync::{Mutex, PoisonError};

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
    previous: TypesafeSecrets,
    rejection: Mutex<Option<CatalogError>>,
    stale: bool,
}

impl EditSecrets {
    pub(in crate::routing::strategy_registration) fn apply(
        &self,
        marker: &mut Marker,
        restore: bool,
    ) -> Result<(), CatalogError> {
        let Marker::Complexity(declared) = marker else {
            return Ok(());
        };
        if restore {
            if self.stale {
                tracing::warn!(
                    "JEV rollback could not refresh the connection, keeping its previous settings"
                );
            }
            declared.typesafe.clone_from(&self.previous);
            return Ok(());
        }
        // Reject inside CatalogUpdater so it re-adds the previous deployment even on a bad declaration.
        let mut rejection = self
            .rejection
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(error) = rejection.take() {
            return Err(error);
        }
        declared.typesafe.clone_from(&self.current);
        Ok(())
    }

    fn retain_previous(&mut self, live: &LiveStrategies, old: &DeploymentSpec) {
        self.stale = true;
        let tags = deployment_tags(&old.to_json());
        let published = live.registration.published.load();
        let entries = published.complexity.entries.get(&old.model_name);
        if let Some(entry) = entries.and_then(|rows| rows.iter().find(|row| row.tags == tags)) {
            self.previous.clone_from(&entry.strategy.typesafe);
        }
    }
}

struct Edit {
    index: usize,
    current: Option<DeploymentSpec>,
    previous: Option<DeploymentSpec>,
}

impl Edit {
    fn plan(published: &DeploymentCatalog, spec: &DeploymentSpec) -> Option<Self> {
        let index = spec.id().and_then(|id| published.id_index.get(id)).copied();
        let old = index.and_then(|position| published.models.get(position));
        if old == Some(spec) {
            return None;
        }
        let current = complexity(spec);
        let previous = old.and_then(complexity);
        if current.is_none() && previous.is_none() {
            return None;
        }
        Some(Self {
            index: index.unwrap_or(published.models.len()),
            current,
            previous,
        })
    }

    fn prepare(self) -> Result<Connections, CatalogError> {
        let current = self
            .current
            .as_ref()
            .map_or(Ok(None), |spec| classifier(self.index, spec));
        let previous = match self.previous {
            Some(spec) => classifier(self.index, &spec)?.map(|config| (spec, config)),
            None => None,
        };
        Ok(Connections { current, previous })
    }
}

fn complexity(spec: &DeploymentSpec) -> Option<DeploymentSpec> {
    matches!(
        strategy_model(spec),
        Some((_, StrategyRouterKind::Complexity))
    )
    .then(|| spec.clone())
}

fn classifier(index: usize, spec: &DeploymentSpec) -> Result<Option<Config>, CatalogError> {
    let mut declared = prepare([(index, spec)], None)?.declared;
    let Some(Marker::Complexity(candidate)) = declared.markers.pop().map(|row| row.marker) else {
        return Ok(None);
    };
    Ok(candidate.jev)
}

struct Connections {
    current: Result<Option<Config>, CatalogError>,
    previous: Option<(DeploymentSpec, Config)>,
}

impl Connections {
    async fn resolve(self, live: &LiveStrategies) -> Admission {
        let deadline = secret_deadline();
        let mut admission = Admission::default();
        let secrets = &mut admission.secrets;
        let current = match self.current {
            Ok(config) => live
                .prefetch(config.as_ref(), deadline)
                .await
                .map_err(CatalogError::from),
            Err(error) => Err(error),
        };
        match current {
            Ok(values) => secrets.current = values,
            Err(error) => secrets.rejection = Mutex::new(Some(error)),
        }
        if let Some((old, config)) = self.previous
            && config.deployment_name.is_none()
        {
            if let Ok(values) = live.prefetch(Some(&config), deadline).await
                && (config.api_key.is_some() || values.api_key.is_some())
            {
                secrets.previous = values;
            } else {
                secrets.retain_previous(live, &old);
            }
        }
        admission
    }
}

impl Admission {
    pub async fn prefetch(
        live: &LiveStrategies,
        published: &DeploymentCatalog,
        spec: &DeploymentSpec,
    ) -> Result<Self, CatalogError> {
        let Some(edit) = Edit::plan(published, spec) else {
            return Ok(Self::default());
        };
        let connections = catalog_work(&live.tasks, move || edit.prepare()).await??;
        Ok(connections.resolve(live).await)
    }

    // The synchronous port can only use secrets that are immediately available.
    pub fn immediate(
        live: &LiveStrategies,
        published: &DeploymentCatalog,
        spec: &DeploymentSpec,
    ) -> Result<Option<Self>, CatalogError> {
        match Edit::plan(published, spec) {
            Some(edit) => Ok(edit.prepare()?.resolve(live).now_or_never()),
            None => Ok(Some(Self::default())),
        }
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
