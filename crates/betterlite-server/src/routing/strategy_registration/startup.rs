use std::collections::{BTreeMap, BTreeSet};
use std::slice;

use betterlite_config::types::Config;
use betterlite_models::decisions::Json;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::quality_router::error::QualityRouterError;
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

// origin holds each row's catalog index from before earlier rounds removed rows, for error paths.
pub(super) fn register<Embedder: RouteEmbedder + 'static>(
    registration: &StrategyRegistration<Embedder>,
    config: &Config,
    catalog: Option<&DeploymentCatalog>,
    origin: &[usize],
) -> Result<Rejected, CatalogError> {
    let Some(installed) = catalog else {
        let indexed = register_configured(registration, &declarations(config)?, &[], true)?;
        return rejected_rows(indexed, Vec::new(), &[]);
    };
    let models = &installed.models;
    if !models.iter().any(|spec| strategy_model(spec).is_some()) {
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
    let indexed = match declared {
        Some(loaded) => register_configured(registration, &loaded, models, deferred.is_empty())?,
        None => Vec::new(),
    };
    rejected_rows(indexed, deferred, models)
}

// Adaptive routers wait while another one failed, since their backends may still change.
fn register_configured<'row, Embedder: RouteEmbedder + 'static>(
    registration: &StrategyRegistration<Embedder>,
    declared: &Declarations,
    models: &'row [DeploymentSpec],
    adaptive: bool,
) -> Result<Vec<Failure<'row>>, CatalogError> {
    let mut rows = models
        .iter()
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
        return Ok(duplicates);
    }
    let facts = &declared.facts;
    let retry = !registration.published.load().semantic.entries.is_empty();
    let mut failures = Vec::new();
    for (deployment, row) in dedicated.into_iter().chain(others) {
        let standalone = matches!(deployment.marker, Marker::Adaptive(_));
        if (retry && matches!(deployment.marker, Marker::Semantic(_)))
            || (standalone && !adaptive)
            || pending(deployment)
        {
            continue;
        }
        let result = if standalone {
            registration.finalize_adaptive(slice::from_ref(deployment), facts)
        } else {
            registration.upsert(None, deployment, facts).map(drop)
        };
        if let Err(error) = result {
            failures.push((row, CatalogError::from(error)));
        }
    }
    if adaptive && failures.is_empty() {
        registration.finalize_adaptive(&declared.markers, facts)?;
    }
    Ok(failures)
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
    models: &[DeploymentSpec],
) -> Result<Rejected, CatalogError> {
    let failing: BTreeSet<usize> = indexed
        .iter()
        .chain(&deferred)
        .filter_map(|(row, _)| row.map(|(index, _)| index))
        .collect();
    let (waiting, independent): (Vec<_>, Vec<_>) = indexed
        .into_iter()
        .partition(|failure| waits(models, &failing, failure));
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

// A quality index missing preferences waits, like adaptive routers, only when every row of that name lacking them is another failing row.
fn waits(models: &[DeploymentSpec], failing: &BTreeSet<usize>, failure: &Failure<'_>) -> bool {
    let (row, error) = failure;
    let CatalogError::Registration(RegistrationError::Quality(
        QualityRouterError::MissingPreferences { model },
    )) = error
    else {
        return false;
    };
    let own = row.map(|(index, _)| index);
    models
        .iter()
        .enumerate()
        .filter(|(_, spec)| {
            spec.model_name == *model
                && !matches!(
                    spec.model_info.get("litellm_routing_preferences"),
                    Some(Json::Object(_))
                )
        })
        .all(|(index, _)| Some(index) != own && failing.contains(&index))
}
