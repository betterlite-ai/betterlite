use thiserror::Error;

use super::constants::{
    COMPETITOR_LLM_TEMPERATURE_VARIABLE, DEFAULT_COMPETITOR_LLM_TEMPERATURE,
    DEFAULT_MAX_COMPETITOR_NAMES, MAX_COMPETITOR_NAMES_VARIABLE,
};

#[derive(Clone, Copy, Debug)]
pub struct CompetitorSettings {
    pub max_competitor_names: usize,
    pub temperature: f64,
}

impl Default for CompetitorSettings {
    fn default() -> Self {
        Self {
            max_competitor_names: DEFAULT_MAX_COMPETITOR_NAMES,
            temperature: DEFAULT_COMPETITOR_LLM_TEMPERATURE,
        }
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum CompetitorSettingsError {
    #[error("environment variable {variable} is not a number: {value}")]
    NotANumber {
        variable: &'static str,
        value: String,
    },
}

impl CompetitorSettings {
    pub fn from_vars(
        get: impl Fn(&str) -> Option<String>,
    ) -> Result<Self, CompetitorSettingsError> {
        let defaults = Self::default();
        let max_competitor_names = match number_text(get(MAX_COMPETITOR_NAMES_VARIABLE)) {
            Some(text) => text
                .parse()
                .map_err(|_error| CompetitorSettingsError::NotANumber {
                    variable: MAX_COMPETITOR_NAMES_VARIABLE,
                    value: text.to_owned(),
                })?,
            None => defaults.max_competitor_names,
        };
        let temperature = match number_text(get(COMPETITOR_LLM_TEMPERATURE_VARIABLE)) {
            Some(text) => text
                .parse()
                .map_err(|_error| CompetitorSettingsError::NotANumber {
                    variable: COMPETITOR_LLM_TEMPERATURE_VARIABLE,
                    value: text.to_owned(),
                })?,
            None => defaults.temperature,
        };
        Ok(Self {
            max_competitor_names,
            temperature,
        })
    }
}

// an empty environment string counts as unset, like LiteLLM's defaults for an unset variable
fn number_text(value: Option<String>) -> Option<String> {
    value
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
}
