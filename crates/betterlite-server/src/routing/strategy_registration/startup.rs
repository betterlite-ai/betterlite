use std::collections::{BTreeMap, BTreeSet};
use std::slice;

use betterlite_config::types::Config;
use betterlite_models::decisions::Json;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::semantic_router::service::RouteEmbedder;
use betterlite_router::strategy_registration::StrategyRegistration;
use betterlite_router::strategy_registration::declarations::{
    Declarations, Marker, MarkerDeployment, declarations,
};
use betterlite_router::strategy_registration::error::RegistrationError;

use super::adaptive::{config_failures, prepare};
use super::catalog::{CatalogError, strategy_model};
use super::pending_classifier::pending_classifier;

type Row<'row> = Option<(usize, &'row DeploymentSpec)>;
type Failure<'row> = (Row<'row>, CatalogError);
type Rejected = BTreeMap<usize, String>;

pub(super) fn register<Embedder>(
    registration: &StrategyRegistration<Embedder>,
    config: &Config,
    catalog: Option<&DeploymentCatalog>,
) -> Result<Rejected, CatalogError>
where
    Embedder: RouteEmbedder + 'static,
{
    let Some(installed) = catalog else {
        return register_configured(registration, &declarations(config)?, &[]);
    };
    let models = &installed.models;
    if strategy_rows(models).next().is_none() {
        return Ok(Rejected::new());
    }
    let current = registration.published.load_full();
    let failures = match prepare(models, &current.adaptive) {
        Ok(prepared) if prepared.failures.is_empty() => {
            return register_configured(registration, &prepared.declared, models);
        }
        Ok(prepared) => prepared.failures,
        Err(error) => config_failures(models, error)?,
    };
    rejected_rows(
        failures
            .into_iter()
            .map(|(index, error)| (models.get(index).map(|spec| (index, spec)), error))
            .collect(),
    )
}

fn strategy_rows(models: &[DeploymentSpec]) -> impl Iterator<Item = (usize, &DeploymentSpec)> {
    models
        .iter()
        .enumerate()
        .filter(|(_, spec)| strategy_model(spec).is_some())
}

fn register_configured<Embedder>(
    registration: &StrategyRegistration<Embedder>,
    declared: &Declarations,
    models: &[DeploymentSpec],
) -> Result<Rejected, CatalogError>
where
    Embedder: RouteEmbedder + 'static,
{
    let mut rows = strategy_rows(models);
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
    let facts = &declared.facts;
    let retry = !registration.published.load().semantic.entries.is_empty();
    let mut failures = Vec::new();
    for (deployment, row) in dedicated.into_iter().chain(others) {
        if (retry && matches!(deployment.marker, Marker::Semantic(_))) || pending(deployment) {
            continue;
        }
        let result = if matches!(deployment.marker, Marker::Adaptive(_)) {
            registration.finalize_adaptive(slice::from_ref(deployment), facts)
        } else {
            registration.upsert(None, deployment, facts).map(drop)
        };
        if let Err(error) = result {
            failures.push((row, CatalogError::from(error)));
        }
    }
    if failures.is_empty() {
        registration.finalize_adaptive(&declared.markers, facts)?;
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
        let default = quality
            .default_model
            .as_ref()
            .or_else(|| quality.config.as_ref()?.default_model.as_ref());
        if default.is_none() {
            continue;
        }
        let key = &deployment.key;
        if !slots.insert(key) {
            let error = RegistrationError::Duplicate {
                label: "Quality-router",
                model_name: key.model_name.clone(),
                tags: key.tags.clone(),
            };
            failures.push((*row, CatalogError::from(error)));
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
    // Quality indexes read every matching row. Retry those errors once the other invalid rows are gone.
    let (quality, other): (Vec<_>, Vec<_>) = failures.into_iter().partition(|(_, error)| {
        matches!(
            error,
            CatalogError::Registration(RegistrationError::Quality(_))
        )
    });
    let relevant = if other.is_empty() { quality } else { other };
    let mut rejected = Rejected::new();
    for (row, error) in relevant {
        let Some((index, id)) = row.and_then(|(index, spec)| {
            let database = spec.model_info.get("db_model") == Some(&Json::Bool(true));
            (database && strategy_model(spec).is_some()).then_some((index, spec.id()?))
        }) else {
            return Err(error);
        };
        tracing::warn!(%error, id, "dropping invalid database router");
        rejected.insert(index, id.to_owned());
    }
    Ok(rejected)
}
