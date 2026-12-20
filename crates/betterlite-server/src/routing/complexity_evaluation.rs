use betterlite_models::decisions::Json;
use thiserror::Error;

use crate::public_endpoints::router_presets::catalog::{
    AutoRouterPresetConfig, AutoRouterPresetRecord, AutoRouterPresetTiers, BUNDLED_CATALOG,
    PresetCatalog, decode_catalog,
};
use crate::public_endpoints::router_presets::error::RouterPresetsError;
use crate::router_dependencies::config_write::validate_config_write;
use crate::router_dependencies::error::ComplexityConfigWriteError;

#[derive(Debug, Error)]
pub enum PresetValidationError {
    #[error(transparent)]
    Catalog(#[from] RouterPresetsError),
    #[error(
        "the bundled auto-router preset '{name}' does not load as a complexity router \
         configuration: {source}"
    )]
    Preset {
        name: String,
        #[source]
        source: ComplexityConfigWriteError,
    },
}

// the preset is handed to the same loader that validates a written complexity_router_config
pub fn validate_preset(
    name: &str,
    preset: &AutoRouterPresetRecord,
) -> Result<(), PresetValidationError> {
    let config = config_json(&preset.complexity_router_config);
    validate_config_write(Some(&config)).map_err(|source| PresetValidationError::Preset {
        name: name.to_owned(),
        source,
    })
}

pub fn validated_catalog(presets: &PresetCatalog) -> Result<(), PresetValidationError> {
    for (name, preset) in presets {
        validate_preset(name, preset)?;
    }
    Ok(())
}

pub fn validated_presets() -> Result<PresetCatalog, PresetValidationError> {
    let presets = decode_catalog(BUNDLED_CATALOG.as_bytes())?;
    validated_catalog(&presets)?;
    Ok(presets)
}

// tiers come first so the rendered config reads like the written YAML the loader accepts
fn config_json(config: &AutoRouterPresetConfig) -> Json {
    let mut fields = config.extra.clone();
    fields.shift_insert(0, "tiers".to_owned(), tiers_json(&config.tiers));
    Json::Object(fields)
}

fn tiers_json(tiers: &AutoRouterPresetTiers) -> Json {
    Json::Object(
        [
            ("SIMPLE", &tiers.simple),
            ("MEDIUM", &tiers.medium),
            ("COMPLEX", &tiers.complex),
            ("REASONING", &tiers.reasoning),
        ]
        .into_iter()
        .map(|(name, models)| {
            let values = models
                .iter()
                .map(|model| Json::Text(model.clone()))
                .collect();
            (name.to_owned(), Json::List(values))
        })
        .collect(),
    )
}

mod tests;
