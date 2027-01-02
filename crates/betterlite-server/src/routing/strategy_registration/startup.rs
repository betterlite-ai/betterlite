use std::collections::{BTreeMap, BTreeSet};
use std::slice;
use std::sync::Arc;

use betterlite_config::sections::quality_router::Deployment as QualityRow;
use betterlite_config::types::Config;
use betterlite_models::decisions::Json;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::quality_router::error::QualityRouterError;
use betterlite_router::strategy_registration::declarations::{
    CatalogFacts, Declarations, Marker, MarkerDeployment, declarations,
};
use betterlite_router::strategy_registration::error::RegistrationError;

use super::adaptive::{config_failures, prepare};
use super::catalog::{CatalogError, strategy_model};
use super::gateway_classifiers::secret_reader::{prefetch, secret_deadline};
use super::{LiveStrategies, catalog_work};
use crate::state::ServerState;

type Row<'row> = Option<(usize, &'row DeploymentSpec)>;
type Failure<'row> = (Row<'row>, CatalogError);
type Rejected = BTreeMap<usize, String>;

struct Batch {
    declared: Option<Declarations>,
    failures: BTreeMap<usize, CatalogError>,
}

// origin holds each row's catalog index from before earlier rounds removed rows, for error paths.
pub(super) async fn register(
    live: &Arc<LiveStrategies>,
    state: &Arc<ServerState>,
    catalog: Option<Arc<DeploymentCatalog>>,
    origin: &[usize],
) -> Result<Rejected, CatalogError> {
    let owned = Arc::clone(state);
    let registration = Arc::clone(live);
    let labels = origin.to_vec();
    let snapshot = catalog.clone();
    let mut batch = catalog_work(&live.tasks, move || {
        load(&registration, &owned.config, snapshot.as_deref(), &labels)
    })
    .await??;
    let mut reads = Vec::new();
    if let Some(declared) = &mut batch.declared {
        let deadline = secret_deadline();
        for deployment in &mut declared.markers {
            let result = if let Marker::Complexity(config) = &mut deployment.marker {
                prefetch(live, config.jev.as_ref(), deadline)
                    .await
                    .map(|values| config.typesafe = values)
            } else {
                Ok(())
            };
            reads.push(result);
        }
    }
    let installed = Arc::clone(live);
    catalog_work(&live.tasks, move || {
        let models = catalog
            .as_ref()
            .map(|view| view.models.as_slice())
            .unwrap_or_default();
        admit(&installed, batch, models, reads)
    })
    .await?
}

fn load(
    live: &LiveStrategies,
    config: &Config,
    catalog: Option<&DeploymentCatalog>,
    origin: &[usize],
) -> Result<Batch, CatalogError> {
    let Some(installed) = catalog else {
        return Ok(Batch {
            declared: Some(declarations(config)?),
            failures: BTreeMap::new(),
        });
    };
    let models = &installed.models;
    if strategy_rows(models).next().is_none() {
        return Ok(Batch {
            declared: None,
            failures: BTreeMap::new(),
        });
    }
    let current = live.registration.published.load_full();
    let (declared, failures) =
        match prepare(origin.iter().copied().zip(models), Some(&current.adaptive)) {
            Ok(prepared) => (Some(prepared.declared), prepared.failures),
            Err(error) => (None, config_failures(models, error, origin)?),
        };
    Ok(Batch { declared, failures })
}

fn admit(
    live: &LiveStrategies,
    batch: Batch,
    models: &[DeploymentSpec],
    reads: Vec<Result<(), RegistrationError>>,
) -> Result<Rejected, CatalogError> {
    let deferred: Vec<_> = batch
        .failures
        .into_iter()
        .map(|(index, error)| (models.get(index).map(|spec| (index, spec)), error))
        .collect();
    let Some(declared) = batch.declared else {
        return rejected_rows(Vec::new(), deferred, &[]);
    };
    // LiteLLM builds the other strategies while it indexes the catalog, before adaptive routers read it.
    let indexed = register_configured(live, &declared, models, deferred.is_empty(), reads)?;
    rejected_rows(indexed, deferred, &declared.facts.quality)
}

fn strategy_rows(models: &[DeploymentSpec]) -> impl Iterator<Item = (usize, &DeploymentSpec)> {
    models
        .iter()
        .enumerate()
        .filter(|(_, spec)| strategy_model(spec).is_some())
}

// Adaptive routers wait while another one failed, since their backends may still change.
fn register_configured<'row>(
    live: &LiveStrategies,
    declared: &Declarations,
    models: &'row [DeploymentSpec],
    adaptive: bool,
    reads: Vec<Result<(), RegistrationError>>,
) -> Result<Vec<Failure<'row>>, CatalogError> {
    let mut rows = strategy_rows(models);
    // Dedicated entries take precedence over complexity companions.
    let (dedicated, others): (Vec<_>, Vec<_>) = declared
        .markers
        .iter()
        .zip(reads)
        .map(|(deployment, read)| (deployment, rows.next(), read))
        .partition(|(deployment, _, _)| matches!(deployment.marker, Marker::Adaptive(_)));
    let duplicates = quality_conflicts(&others);
    if !duplicates.is_empty() {
        return Ok(duplicates);
    }
    let facts = &declared.facts;
    let registration = &live.registration;
    let retry = !registration.published.load().semantic.entries.is_empty();
    let mut failures = Vec::new();
    for (deployment, row, read) in dedicated.into_iter().chain(others) {
        if retry && matches!(deployment.marker, Marker::Semantic(_)) {
            continue;
        }
        if let Err(error) = read.and_then(|()| register_marker(live, deployment, facts, adaptive)) {
            failures.push((row, CatalogError::from(error)));
        }
    }
    if adaptive && failures.is_empty() {
        registration.finalize_adaptive(&declared.markers, facts)?;
    }
    Ok(failures)
}

fn register_marker(
    live: &LiveStrategies,
    deployment: &MarkerDeployment,
    facts: &CatalogFacts,
    adaptive: bool,
) -> Result<(), RegistrationError> {
    match &deployment.marker {
        Marker::Adaptive(_) if !adaptive => Ok(()),
        Marker::Adaptive(_) => live
            .registration
            .finalize_adaptive(slice::from_ref(deployment), facts),
        Marker::Semantic(_) | Marker::Complexity(_) | Marker::Quality(_) => {
            live.registration.upsert(None, deployment, facts).map(drop)
        }
    }
}

// LiteLLM reserves quality slots before lazily building indexes over the surviving model list.
fn quality_conflicts<'row>(
    candidates: &[(&MarkerDeployment, Row<'row>, Result<(), RegistrationError>)],
) -> Vec<Failure<'row>> {
    let mut slots = BTreeSet::new();
    let mut failures = Vec::new();
    for (deployment, row, _) in candidates {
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
