use std::collections::{BTreeMap, BTreeSet};
use std::mem;
use std::slice;

use betterlite_config::loader::ConfigError;
use betterlite_config::sections::adaptive_classification::{Deployment, Settings};
use betterlite_config::sections::custom_dimensions::LoadError;
use betterlite_config::types::Config;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::adaptive_classification::config::{
    AdaptiveRouterConfig, AdaptiveRouterPreferences,
};
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::complexity_scoring::config::{Config as Scoring, TierModelValue};
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::router_predicates::kinds::joins_adaptive_routing;
use betterlite_router::strategy_registration::declarations::{
    CatalogFacts, Declarations, Marker, declarations,
};
use betterlite_router::strategy_registration::error::RegistrationError;
use betterlite_router::strategy_registration::registry::{AdaptiveEntry, Registry};
use betterlite_router::strategy_router_kind::{StrategyRouterKind, classify_strategy_router_model};

use super::catalog::{COMPLEXITY_CONFIG, CatalogError, catalog_config, strategy_model};
use super::deferral::defer;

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

// None skips the adaptive pass, so vacant slots stay unresolved and Prepared holds no failure.
pub(super) fn prepare<'spec, Specs>(
    specs: Specs,
    adaptive: Option<&Registry<AdaptiveEntry>>,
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
    let Some(active) = adaptive else {
        return Ok(Prepared { declared, failures });
    };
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

// upsert_deployment runs the adaptive pass only when the new or the replaced deployment takes part in it
pub(super) fn participates(
    published: &DeploymentCatalog,
    spec: &DeploymentSpec,
    replaced: Option<&usize>,
) -> bool {
    let previous = replaced.and_then(|index| published.models.get(*index));
    [Some(spec), previous].into_iter().flatten().any(|row| {
        joins_adaptive_routing(
            &row.litellm_params,
            |model| match classify_strategy_router_model(model) {
                Some(StrategyRouterKind::Adaptive) => Some("adaptive"),
                Some(StrategyRouterKind::Complexity) => Some("complexity"),
                Some(StrategyRouterKind::Semantic | StrategyRouterKind::Quality) | None => None,
            },
        )
    })
}

pub(super) fn config_failures(
    specs: &[DeploymentSpec],
    original: CatalogError,
) -> Result<BTreeMap<usize, CatalogError>, CatalogError> {
    let mut probe = specs.to_vec();
    let mut failures = BTreeMap::new();
    let mut result = Err(original);
    while let Err(error) = result {
        if let Some(index) = isolate_conversion(&mut probe, &error) {
            failures.entry(index).or_insert(error);
        } else if failures.is_empty()
            && matches!(error, CatalogError::Config(ConfigError::Yaml { .. }))
        {
            failures.extend(probe.iter_mut().enumerate().filter_map(isolate_yaml));
            if failures.is_empty() {
                return Err(error);
            }
        } else {
            return Err(error);
        }
        // Later conversions can still report unsupported keys. Keep every row at its original index.
        result = Deferred::default().load(&probe.iter().collect::<Vec<_>>());
    }
    Ok(failures)
}

fn isolate_yaml((index, row): (usize, &mut DeploymentSpec)) -> Option<(usize, CatalogError)> {
    let malformed = |spec: &DeploymentSpec| {
        Deferred::default()
            .load(&[spec])
            .err()
            .filter(|error| matches!(error, CatalogError::Config(ConfigError::Yaml { .. })))
    };
    if row.model_info.get("db_model") != Some(&Json::Bool(true))
        || !row.litellm_params.contains_key(COMPLEXITY_CONFIG)
    {
        return None;
    }
    let error = malformed(row)?;
    let mut probe = row.clone();
    let config = row.litellm_params.get_mut(COMPLEXITY_CONFIG)?;
    if let Json::Object(fields) = config {
        fields.retain(|name, value| {
            let single = JsonObject::from([(name.clone(), value.clone())]);
            let params = &mut probe.litellm_params;
            params.insert(COMPLEXITY_CONFIG.to_owned(), Json::Object(single));
            malformed(&probe).is_none()
        });
    } else {
        *config = Json::Null;
    }
    Some((index, error))
}

fn isolate_conversion(rows: &mut [DeploymentSpec], error: &CatalogError) -> Option<usize> {
    let CatalogError::Config(
        ConfigError::InvalidScalar { path, .. }
        | ConfigError::InvalidFloat { path, .. }
        | ConfigError::InvalidInteger { path, .. }
        | ConfigError::MissingEnvironment { path, .. }
        | ConfigError::CustomDimensions(LoadError::Dimension { path, .. }),
    ) = error
    else {
        return None;
    };
    let mut keys = path.strip_prefix("model_list.")?.split('.');
    let index = keys.next()?.parse::<usize>().ok()?;
    let row = rows.get_mut(index)?;
    match (keys.next()?, keys.next()?) {
        ("litellm_params", COMPLEXITY_CONFIG) => {
            let Json::Object(config) = row.litellm_params.get_mut(COMPLEXITY_CONFIG)? else {
                return None;
            };
            config.shift_remove(keys.next()?)
        }
        ("litellm_params", key) => row.litellm_params.shift_remove(key),
        ("model_info", key) => row.model_info.shift_remove(key),
        _other => None,
    }?;
    Some(index)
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
            if let Some(error) = defer(probe, index, true)? {
                self.routers.insert(index, error);
            }
            if let Some(error) = defer(probe, index, false)? {
                self.preferences.insert(index, error);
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
