use std::collections::{BTreeMap, BTreeSet};
use std::slice;

use betterlite_config::loader::ConfigError;
use betterlite_config::sections::custom_dimensions::LoadError;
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

use super::adaptive::{malformed_strategy_row, prepare};
use super::catalog::{CatalogError, strategy_model};
use super::pending_classifier::pending_classifier;

type Row<'row> = Option<(usize, &'row DeploymentSpec)>;
type Failure<'row> = (Row<'row>, CatalogError);
type Rejected = BTreeMap<usize, String>;

pub(super) fn register<E>(
    registration: &StrategyRegistration<E>,
    config: &Config,
    catalog: Option<&DeploymentCatalog>,
) -> Result<Rejected, CatalogError>
where
    E: RouteEmbedder + 'static,
{
    let Some(installed) = catalog else {
        return register_configured(registration, &declarations(config)?, None);
    };
    let models = &installed.models;
    if !models.iter().any(|spec| strategy_model(spec).is_some()) {
        return Ok(Rejected::new());
    }
    let current = registration.published.load_full();
    match prepare(models, &current.adaptive) {
        Ok(prepared) if prepared.failures.is_empty() => {
            register_configured(registration, &prepared.declared, catalog)
        }
        Ok(prepared) => rejected_rows(
            prepared
                .failures
                .into_iter()
                .map(|(index, error)| (models.get(index).map(|spec| (index, spec)), error))
                .collect(),
        ),
        Err(error) => {
            let row = failed_config_row(models, &error);
            Ok(Rejected::from([rejected_row(row, error)?]))
        }
    }
}

fn failed_config_row<'row>(models: &'row [DeploymentSpec], error: &CatalogError) -> Row<'row> {
    let path = match error {
        CatalogError::Config(
            ConfigError::InvalidScalar { path, .. }
            | ConfigError::InvalidFloat { path, .. }
            | ConfigError::InvalidInteger { path, .. }
            | ConfigError::MissingEnvironment { path, .. }
            | ConfigError::CustomDimensions(LoadError::Dimension { path, .. }),
        ) => path,
        CatalogError::Config(ConfigError::Yaml { .. }) => return malformed_strategy_row(models),
        CatalogError::Worker(_)
        | CatalogError::Registration(_)
        | CatalogError::Config(
            ConfigError::Environment { .. }
            | ConfigError::LoadThread { .. }
            | ConfigError::Unsupported { .. },
        ) => return None,
    };
    let (row, _) = path.strip_prefix("model_list.")?.split_once('.')?;
    let index = row.parse::<usize>().ok()?;
    models.get(index).map(|spec| (index, spec))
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
            failures.push((row, CatalogError::from(error)));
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
    relevant
        .into_iter()
        .map(|(row, error)| rejected_row(row, error))
        .collect()
}

fn rejected_row(row: Row<'_>, error: CatalogError) -> Result<(usize, String), CatalogError> {
    let Some((index, id)) = row
        .filter(|(_, spec)| {
            spec.model_info.get("db_model") == Some(&Json::Bool(true))
                && strategy_model(spec).is_some()
        })
        .and_then(|(index, spec)| spec.id().map(|id| (index, id)))
    else {
        return Err(error);
    };
    tracing::warn!(%error, id, "dropping invalid database router");
    Ok((index, id.to_owned()))
}
