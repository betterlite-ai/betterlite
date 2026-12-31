use std::collections::{BTreeMap, BTreeSet};
use std::mem;
use std::slice;

use betterlite_config::loader::ConfigError;
use betterlite_config::sections::adaptive_classification::{Deployment, Settings};
use betterlite_config::sections::custom_dimensions::LoadError;
use betterlite_config::types::Config;
use betterlite_models::decisions::Json;
use betterlite_router::adaptive_classification::config::{
    AdaptiveRouterConfig, AdaptiveRouterPreferences,
};
use betterlite_router::complexity_scoring::config::{Config as Scoring, TierModelValue};
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::strategy_registration::declarations::{
    CatalogFacts, Declarations, Marker, declarations,
};
use betterlite_router::strategy_registration::error::RegistrationError;
use betterlite_router::strategy_registration::registry::{AdaptiveEntry, Registry};
use betterlite_router::strategy_router_kind::StrategyRouterKind;

use super::catalog::{
    COMPLEXITY_CONFIG, CatalogError, adaptive_error, catalog_config, strategy_model,
};

pub(super) struct Prepared {
    pub declared: Declarations,
    pub failures: BTreeMap<usize, CatalogError>,
}

impl Prepared {
    pub(super) fn checked(self) -> Result<Declarations, CatalogError> {
        if let Some(error) = self.failures.into_values().next() {
            return Err(error);
        }
        Ok(self.declared)
    }
}

#[derive(Default)]
struct Deferred {
    routers: BTreeMap<usize, ConfigError>,
    preferences: BTreeMap<usize, ConfigError>,
}

pub(super) fn prepare<'spec, Specs>(
    specs: Specs,
    active: &Registry<AdaptiveEntry>,
) -> Result<Prepared, CatalogError>
where
    Specs: IntoIterator<Item = &'spec DeploymentSpec>,
{
    let rows: Vec<_> = specs.into_iter().collect();
    let mut deferred = Deferred::default();
    let mut loaded = deferred.load(&rows)?;
    // The global resolver validates every row. Only a new slot needs its adaptive settings.
    let settings = mem::take(&mut loaded.sections.adaptive_classification);
    let mut declared = declarations(&loaded)?;
    let mut failures = BTreeMap::new();
    let mut occupied = BTreeSet::new();
    // Dedicated routers claim their slots before complexity placements, regardless of catalog order.
    let (dedicated, rest): (Vec<_>, Vec<_>) = rows
        .iter()
        .enumerate()
        .filter(|(_, row)| strategy_model(row).is_some())
        .zip(&mut declared.markers)
        .partition(|(_, entry)| matches!(entry.marker, Marker::Adaptive(_)));
    for ((index, _), marker) in dedicated.into_iter().chain(rest) {
        if active.contains(&marker.key) || occupied.contains(&marker.key) {
            continue;
        }
        let result = deferred.resolve(index, &mut marker.marker, &settings, &mut declared.facts);
        if let Err(error) = result {
            failures.insert(index, error);
            continue;
        }
        if matches!(marker.marker, Marker::Adaptive(Some(_))) {
            occupied.insert(&marker.key);
        }
    }
    Ok(Prepared { declared, failures })
}

pub(super) fn malformed_complexity_row(
    specs: &[DeploymentSpec],
) -> Result<Option<(usize, &DeploymentSpec)>, CatalogError> {
    let mut probe = specs.to_vec();
    let mut first = None;
    for (index, (spec, edited)) in specs.iter().zip(&mut probe).enumerate() {
        if spec.model_info.get("db_model") == Some(&Json::Bool(true))
            && matches!(
                strategy_model(spec),
                Some((_, StrategyRouterKind::Complexity))
            )
            && matches!(
                Deferred::default().load(&[spec]),
                Err(CatalogError::Config(ConfigError::Yaml { .. }))
            )
        {
            first.get_or_insert((index, spec));
            edited.litellm_params.shift_remove(COMPLEXITY_CONFIG);
        }
    }
    // Keep the row positions and metadata while the loader checks the rest of the catalog.
    if first.is_some()
        && let Err(error) = Deferred::default().load(&probe.iter().collect::<Vec<_>>())
        && indexed_config_path(&error).is_none()
    {
        return Err(error);
    }
    Ok(first)
}

// These conversions run after the loader checks the document's unsupported paths.
pub(super) fn indexed_config_path(error: &CatalogError) -> Option<&str> {
    match error {
        CatalogError::Config(
            ConfigError::InvalidScalar { path, .. }
            | ConfigError::InvalidFloat { path, .. }
            | ConfigError::InvalidInteger { path, .. }
            | ConfigError::MissingEnvironment { path, .. }
            | ConfigError::CustomDimensions(LoadError::Dimension { path, .. }),
        ) => Some(path),
        CatalogError::Worker(_)
        | CatalogError::Registration(_)
        | CatalogError::Config(
            ConfigError::Environment { .. }
            | ConfigError::LoadThread { .. }
            | ConfigError::Unsupported { .. }
            | ConfigError::Yaml { .. },
        ) => None,
    }
}

impl Deferred {
    fn load(&mut self, specs: &[&DeploymentSpec]) -> Result<Config, CatalogError> {
        let original = match catalog_config(specs.iter().copied()) {
            Err(CatalogError::Config(
                error @ (ConfigError::Yaml { .. }
                | ConfigError::InvalidScalar { .. }
                | ConfigError::InvalidInteger { .. }
                | ConfigError::InvalidFloat { .. }
                | ConfigError::MissingEnvironment { .. }),
            )) => error,
            result => return result,
        };
        // Defer only malformed database settings. Reload all rows so unsupported paths keep their indices.
        let mut catalog: Vec<_> = specs.iter().copied().cloned().collect();
        for (index, probe) in catalog.iter_mut().enumerate() {
            if probe.model_info.get("db_model") != Some(&Json::Bool(true)) {
                continue;
            }
            if probe.litellm_params.contains_key("adaptive_router_config")
                && let Some(error) = adaptive_error(probe, true)?
            {
                self.routers.insert(index, error);
                probe.litellm_params.shift_remove("adaptive_router_config");
            }
            if probe.model_info.contains_key("adaptive_router_preferences")
                && let Some(error) = adaptive_error(probe, false)?
            {
                self.preferences.insert(index, error);
                probe.model_info.shift_remove("adaptive_router_preferences");
            }
        }
        if self.routers.is_empty() && self.preferences.is_empty() {
            return Err(CatalogError::Config(original));
        }
        catalog_config(&catalog)
    }

    fn resolve(
        &mut self,
        index: usize,
        marker: &mut Marker,
        settings: &Settings,
        facts: &mut CatalogFacts,
    ) -> Result<(), CatalogError> {
        match marker {
            Marker::Adaptive(slot) => {
                let input = checked_row(&mut self.routers, settings, index)?
                    .and_then(|row| row.config.as_ref())
                    .ok_or(RegistrationError::MissingAdaptiveConfig)?;
                let configured =
                    AdaptiveRouterConfig::resolve(input).map_err(RegistrationError::from)?;
                let names = configured.available_models.iter().map(String::as_str);
                resolve_preferences(&mut self.preferences, names, settings, facts)?;
                *slot = Some(configured);
                Ok(())
            }
            Marker::Complexity(tiers) if tiers.adaptive.adaptive => {
                let scoring = Scoring::resolve(&tiers.scoring).map_err(RegistrationError::from)?;
                let names = scoring.tier_models.values().flat_map(|pool| match pool {
                    TierModelValue::Single(name) => slice::from_ref(name),
                    TierModelValue::Pool(models) => models.as_slice(),
                });
                resolve_preferences(
                    &mut self.preferences,
                    names.map(String::as_str),
                    settings,
                    facts,
                )
            }
            Marker::Semantic(_) | Marker::Quality(_) | Marker::Complexity(_) => Ok(()),
        }
    }
}

fn resolve_preferences<'name, Names>(
    errors: &mut BTreeMap<usize, ConfigError>,
    names: Names,
    settings: &Settings,
    facts: &mut CatalogFacts,
) -> Result<(), CatalogError>
where
    Names: IntoIterator<Item = &'name str>,
{
    names.into_iter().try_for_each(|name| {
        let candidate = facts
            .models
            .iter_mut()
            .enumerate()
            .find(|(_, model)| model.model_name == name);
        if let Some((index, model)) = candidate {
            let declared = checked_row(errors, settings, index)?;
            if model.preferences.is_none() {
                model.preferences = declared
                    .and_then(|row| row.preferences.as_ref())
                    .map(AdaptiveRouterPreferences::resolve)
                    .transpose()
                    .map_err(RegistrationError::from)?;
            }
        }
        Ok(())
    })
}

fn checked_row<'settings>(
    errors: &mut BTreeMap<usize, ConfigError>,
    settings: &'settings Settings,
    index: usize,
) -> Result<Option<&'settings Deployment>, CatalogError> {
    if let Some(error) = errors.remove(&index) {
        return Err(CatalogError::Config(error));
    }
    Ok(settings.deployments.get(index).and_then(Option::as_ref))
}
