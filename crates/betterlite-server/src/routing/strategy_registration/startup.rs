use std::collections::{BTreeMap, BTreeSet};
use std::slice;

use betterlite_config::sections::adaptive_classification::Settings;
use betterlite_config::types::Config;
use betterlite_models::decisions::Json;
use betterlite_router::adaptive_classification::config::resolve;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::semantic_router::service::RouteEmbedder;
use betterlite_router::strategy_registration::StrategyRegistration;
use betterlite_router::strategy_registration::declarations::{
    Declarations, Marker, MarkerDeployment, declarations,
};
use betterlite_router::strategy_registration::error::RegistrationError;

use super::catalog::{CatalogError, catalog_config, strategy_model};
use super::pending_classifier::pending_classifier;

type Row<'row> = Option<(usize, &'row DeploymentSpec)>;
type Failure<'row> = (Row<'row>, RegistrationError);
type Rejected = BTreeMap<usize, String>;

pub(super) fn register<E>(
    registration: &StrategyRegistration<E>,
    config: &Config,
    catalog: Option<&DeploymentCatalog>,
) -> Result<Rejected, CatalogError>
where
    E: RouteEmbedder + 'static,
{
    let declared = if let Some(installed) = catalog {
        if !installed
            .models
            .iter()
            .any(|spec| strategy_model(spec).is_some())
        {
            return Ok(Rejected::new());
        }
        let loaded = catalog_config(&installed.models)?;
        match declarations(&loaded) {
            Ok(valid) => valid,
            Err(RegistrationError::AdaptiveConfig(_)) => {
                return invalid_adaptive(installed, loaded.sections.adaptive_classification);
            }
            Err(error) => return Err(CatalogError::from(error)),
        }
    } else {
        declarations(config)?
    };
    register_configured(registration, &declared, catalog)
}

// The shared resolver stops on its first error. Only on failure, locate the bad rows in the same typed section.
fn invalid_adaptive(
    catalog: &DeploymentCatalog,
    settings: Settings,
) -> Result<Rejected, CatalogError> {
    let mut failures = Vec::new();
    for (row, deployment) in catalog.models.iter().enumerate().zip(settings.deployments) {
        let single = Settings {
            deployments: vec![deployment],
        };
        if let Err(error) = resolve(&single) {
            failures.push((Some(row), RegistrationError::AdaptiveConfig(error)));
        }
    }
    rejected_rows(failures)
}

fn register_configured<E>(
    registration: &StrategyRegistration<E>,
    declared: &Declarations,
    catalog: Option<&DeploymentCatalog>,
) -> Result<Rejected, CatalogError>
where
    E: RouteEmbedder + 'static,
{
    let mut rows = catalog
        .into_iter()
        .flat_map(|value| &value.models)
        .enumerate()
        .filter(|(_, spec)| strategy_model(spec).is_some());
    // Dedicated entries take precedence over complexity companions.
    let (dedicated, others): (Vec<_>, Vec<_>) = declared
        .markers
        .iter()
        .map(|deployment| (deployment, rows.next()))
        .partition(|(deployment, _)| matches!(deployment.marker, Marker::Adaptive(_)));
    let duplicates = quality_conflicts(&others);
    if !duplicates.is_empty() {
        return rejected_rows(duplicates);
    }
    let retry = !registration.published.load().semantic.entries.is_empty();
    let mut failures = Vec::new();
    for (deployment, row) in dedicated.into_iter().chain(others) {
        if (retry && matches!(deployment.marker, Marker::Semantic(_))) || pending(deployment) {
            continue;
        }
        let result = if matches!(deployment.marker, Marker::Adaptive(_)) {
            registration.finalize_adaptive(slice::from_ref(deployment), &declared.facts)
        } else {
            registration
                .upsert(None, deployment, &declared.facts)
                .map(drop)
        };
        if let Err(error) = result {
            failures.push((row, error));
        }
    }
    if failures.is_empty() {
        registration.finalize_adaptive(&declared.markers, &declared.facts)?;
    }
    rejected_rows(failures)
}

// LiteLLM reserves quality slots before lazily building indexes over the surviving model list.
fn quality_conflicts<'row>(candidates: &[(&MarkerDeployment, Row<'row>)]) -> Vec<Failure<'row>> {
    let mut slots = BTreeSet::new();
    let mut failures = Vec::new();
    for (deployment, row) in candidates {
        let Marker::Quality(quality) = &deployment.marker else {
            continue;
        };
        // A missing default fails construction before the router can claim the slot.
        let configured = quality
            .config
            .as_ref()
            .and_then(|config| config.default_model.as_ref());
        if quality.default_model.as_ref().or(configured).is_none() {
            continue;
        }
        let key = &deployment.key;
        if !slots.insert(key) {
            let error = RegistrationError::Duplicate {
                label: "Quality-router",
                model_name: key.model_name.clone(),
                tags: key.tags.clone(),
            };
            failures.push((*row, error));
        }
    }
    failures
}

fn pending(deployment: &MarkerDeployment) -> bool {
    if let Marker::Complexity(complexity) = &deployment.marker
        && let Some(kind) = pending_classifier(complexity)
    {
        tracing::warn!(
            model_name = %deployment.key.model_name,
            classifier_type = %kind.name(),
            "complexity router not registered: its classifier has no production completion yet"
        );
        return true;
    }
    false
}

fn rejected_rows(failures: Vec<Failure<'_>>) -> Result<Rejected, CatalogError> {
    let mut rejected = Rejected::new();
    // Quality indexes read every matching row. Retry those errors once the other invalid rows are gone.
    let rebuild = failures
        .iter()
        .any(|(_, error)| !matches!(error, RegistrationError::Quality(_)));
    for (row, error) in failures {
        if rebuild && matches!(error, RegistrationError::Quality(_)) {
            continue;
        }
        let Some((index, id)) = row
            .filter(|(_, spec)| spec.model_info.get("db_model") == Some(&Json::Bool(true)))
            .and_then(|(index, spec)| spec.id().map(|id| (index, id)))
        else {
            return Err(CatalogError::from(error));
        };
        tracing::warn!(%error, id, "dropping invalid database router");
        rejected.insert(index, id.to_owned());
    }
    Ok(rejected)
}
