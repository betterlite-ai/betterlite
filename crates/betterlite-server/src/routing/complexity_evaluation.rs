use betterlite_router::complexity_evaluation::error::EvaluationError;
use betterlite_router::complexity_evaluation::presets::{
    AutoRouterPreset, PresetCatalog, bundled_presets,
};
use thiserror::Error;

use crate::router_dependencies::config_write::validate_config_write;
use crate::router_dependencies::error::ComplexityConfigWriteError;

#[derive(Debug, Error)]
pub enum PresetValidationError {
    #[error(transparent)]
    Catalog(#[from] EvaluationError),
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
pub fn validate_preset(name: &str, preset: &AutoRouterPreset) -> Result<(), PresetValidationError> {
    let config = preset.complexity_router_config.to_json();
    validate_config_write(Some(&config)).map_err(|source| PresetValidationError::Preset {
        name: name.to_owned(),
        source,
    })
}

pub fn validated_presets() -> Result<PresetCatalog, PresetValidationError> {
    let presets = bundled_presets()?;
    for (name, preset) in &presets {
        validate_preset(name, preset)?;
    }
    Ok(presets)
}

mod tests;
