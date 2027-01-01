use std::collections::{BTreeMap, BTreeSet};
use std::slice;

use betterlite_config::sections::quality_router::Deployment as QualityRow;
use betterlite_config::types::Config;
use betterlite_models::decisions::Json;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::quality_router::error::QualityRouterError;
use betterlite_router::semantic_router::service::RouteEmbedder;
use betterlite_router::strategy_registration::StrategyRegistration;
use betterlite_router::strategy_registration::declarations::{
    CatalogFacts, Declarations, Marker, MarkerDeployment, declarations,
};
use betterlite_router::strategy_registration::error::RegistrationError;

use super::adaptive::{config_failures, prepare};
use super::catalog::{CatalogError, strategy_model};
use super::pending_classifier::pending_classifier;

type Row<'row> = Option<(usize, &'row DeploymentSpec)>;
type Failure<'row> = (Row<'row>, CatalogError);
type Rejected = BTreeMap<usize, String>;

// origin holds each row's catalog index from before earlier rounds removed rows, for error paths.
pub(super) fn register<Embedder>(
    registration: &StrategyRegistration<Embedder>,
    config: &Config,
    catalog: Option<&DeploymentCatalog>,
    origin: &[usize],
) -> Result<Rejected, CatalogError>
where
    Embedder: RouteEmbedder + 'static,
{
    let Some(installed) = catalog else {
        let indexed = register_configured(registration, &declarations(config)?, &[], true)?;
        return rejected_rows(indexed, Vec::new(), &[]);
    };
    let models = &installed.models;
    if strategy_rows(models).next().is_none() {
        return Ok(Rejected::new());
    }
    let current = registration.published.load_full();
    let (declared, failures) =
        match prepare(origin.iter().copied().zip(models), Some(&current.adaptive)) {
            Ok(prepared) => (Some(prepared.declared), prepared.failures),
            Err(error) => (None, config_failures(models, error, origin)?),
        };
    let deferred: Vec<_> = failures
        .into_iter()
        .map(|(index, error)| (models.get(index).map(|spec| (index, spec)), error))
        .collect();
    // LiteLLM builds the other strategies while it indexes the catalog, before adaptive routers read it.
    let indexed = match &declared {
        Some(loaded) => register_configured(registration, loaded, models, deferred.is_empty())?,
        None => Vec::new(),
    };
    let quality = declared
        .as_ref()
        .map(|loaded| loaded.facts.quality.as_slice());
    rejected_rows(indexed, deferred, quality.unwrap_or_default())
}

fn strategy_rows(models: &[DeploymentSpec]) -> impl Iterator<Item = (usize, &DeploymentSpec)> {
    models
        .iter()
        .enumerate()
        .filter(|(_, spec)| strategy_model(spec).is_some())
}

// Adaptive routers wait while another one failed, since their backends may still change.
fn register_configured<'row, Embedder>(
    registration: &StrategyRegistration<Embedder>,
    declared: &Declarations,
    models: &'row [DeploymentSpec],
    adaptive: bool,
) -> Result<Vec<Failure<'row>>, CatalogError>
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
        return Ok(duplicates);
    }
    let facts = &declared.facts;
    let retry = !registration.published.load().semantic.entries.is_empty();
    let mut failures = Vec::new();
    for (deployment, row) in dedicated.into_iter().chain(others) {
        if (retry && matches!(deployment.marker, Marker::Semantic(_))) || pending(deployment) {
            continue;
        }
        if let Err(error) = register_marker(registration, deployment, facts, adaptive) {
            failures.push((row, CatalogError::from(error)));
        }
    }
    if adaptive && failures.is_empty() {
        registration.finalize_adaptive(&declared.markers, facts)?;
    }
    Ok(failures)
}

fn register_marker<Embedder>(
    registration: &StrategyRegistration<Embedder>,
    deployment: &MarkerDeployment,
    facts: &CatalogFacts,
    adaptive: bool,
) -> Result<(), RegistrationError>
where
    Embedder: RouteEmbedder + 'static,
{
    match &deployment.marker {
        Marker::Adaptive(_) if !adaptive => Ok(()),
        Marker::Adaptive(_) => registration.finalize_adaptive(slice::from_ref(deployment), facts),
        Marker::Semantic(_) | Marker::Complexity(_) | Marker::Quality(_) => {
            registration.upsert(None, deployment, facts).map(drop)
        }
    }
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

fn rejected_rows<'row>(
    indexed: Vec<Failure<'row>>,
    deferred: Vec<Failure<'row>>,
    quality: &[QualityRow],
) -> Result<Rejected, CatalogError> {
    let failing: BTreeSet<usize> = indexed
        .iter()
        .chain(&deferred)
        .filter_map(|(row, _)| row.map(|(index, _)| index))
        .collect();
    let (waiting, independent): (Vec<_>, Vec<_>) = indexed
        .into_iter()
        .partition(|failure| waits(quality, &failing, failure));
    let relevant = [independent, deferred, waiting]
        .into_iter()
        .find(|group| !group.is_empty())
        .unwrap_or_default();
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

// The first missing preference can mask an absent model that removing failed rows cannot fix.
fn waits(quality: &[QualityRow], failing: &BTreeSet<usize>, failure: &Failure<'_>) -> bool {
    let (row, error) = failure;
    let (Some((own, _)), CatalogError::Registration(RegistrationError::Quality(source))) =
        (*row, error)
    else {
        return false;
    };
    let Some(config) = quality.get(own).and_then(|router| router.config.as_ref()) else {
        return false;
    };
    matches!(source, QualityRouterError::MissingPreferences { .. })
        && config.available_models.iter().all(|name| {
            quality.iter().any(|deployment| {
                deployment.model_name == *name && deployment.preferences.is_some()
            })
        })
        && quality
            .iter()
            .enumerate()
            .filter(|(_, deployment)| {
                deployment.preferences.is_none()
                    && config.available_models.contains(&deployment.model_name)
            })
            .all(|(index, _)| index != own && failing.contains(&index))
}
