use std::collections::BTreeMap;
use std::io::Write as _;

use betterlite_secret_managers::secret_lookup::SecretLookup;
use rust_decimal::Decimal;

use super::LifespanInputs;
use super::config_source::CliValues;
use super::error::LifespanError;
use super::feedback;
use crate::banner::show_banner;
use crate::verbose_levels::{LevelPlan, LogLevel};

const FEEDBACK_BOX_VARIABLE: &str = "LITELLM_DONT_SHOW_FEEDBACK_BOX";
const AZURE_API_VERSION_VARIABLE: &str = "AZURE_API_VERSION";
const LOG_LEVEL_VARIABLE: &str = "LITELLM_LOG";

// initialize()'s signature defaults, applied when the worker config omits a key
const DEFAULT_REQUEST_TIMEOUT: f64 = 600.0;
const DEFAULT_DROP_PARAMS: bool = true;
const DEFAULT_ADD_FUNCTION_TO_PROMPT: bool = true;

#[derive(Debug, Clone, PartialEq)]
pub struct CliModelParams {
    pub alias: Option<String>,
    pub api_base: Option<String>,
    pub headers: Option<BTreeMap<String, String>>,
    pub max_tokens: Option<i64>,
    pub temperature: Option<f64>,
    pub request_timeout: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliGeneralConfig {
    pub drop_params: bool,
    pub add_function_to_prompt: bool,
    pub max_budget: Option<Decimal>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CliModelConfig {
    pub model: Option<String>,
    pub params: CliModelParams,
    pub general: CliGeneralConfig,
}

impl CliModelConfig {
    #[must_use]
    pub fn from_values(values: &CliValues) -> Self {
        let request_timeout = values.request_timeout.unwrap_or(DEFAULT_REQUEST_TIMEOUT);
        Self {
            model: values.model.clone(),
            params: CliModelParams {
                alias: values.alias.clone().filter(|text| !text.is_empty()),
                api_base: values.api_base.clone().filter(|text| !text.is_empty()),
                headers: values.headers.clone().filter(|headers| !headers.is_empty()),
                max_tokens: values.max_tokens.filter(|tokens| *tokens != 0),
                temperature: values
                    .temperature
                    .filter(|temperature| *temperature != 0.0_f64),
                request_timeout: (request_timeout != 0.0_f64).then_some(request_timeout),
            },
            general: CliGeneralConfig {
                drop_params: values.drop_params.unwrap_or(DEFAULT_DROP_PARAMS),
                add_function_to_prompt: values
                    .add_function_to_prompt
                    .unwrap_or(DEFAULT_ADD_FUNCTION_TO_PROMPT),
                max_budget: values.max_budget.filter(|budget| *budget != Decimal::ZERO),
            },
        }
    }
}

pub async fn run(
    inputs: &mut LifespanInputs,
    values: &CliValues,
    secrets: &SecretLookup,
) -> Result<(Option<String>, CliModelConfig), LifespanError> {
    show_banner(inputs.output.as_mut())?;
    if !feedback_suppressed(&inputs.environment)? {
        inputs
            .output
            .write_all(feedback::box_text(feedback::chosen_message()).as_bytes())
            .map_err(|source| LifespanError::Output { source })?;
    }
    inputs
        .startup
        .apply_verbose_levels(level_plan(values, &inputs.environment));
    let loaded = values.config.as_deref().filter(|text| !text.is_empty());
    if let Some(path) = loaded {
        inputs.load_config_file(path, secrets).await?;
    }
    if let Some(api_version) = values.api_version.clone().filter(|text| !text.is_empty()) {
        inputs
            .environment
            .insert(AZURE_API_VERSION_VARIABLE.to_owned(), api_version);
    }
    let cli_model = CliModelConfig::from_values(values);
    inputs.startup.install_cli_model(&cli_model).await?;
    Ok((loaded.map(str::to_owned), cli_model))
}

fn feedback_suppressed(environment: &BTreeMap<String, String>) -> Result<bool, LifespanError> {
    let Some(text) = environment.get(FEEDBACK_BOX_VARIABLE) else {
        return Ok(false);
    };
    Ok(betterlite_env::flag(FEEDBACK_BOX_VARIABLE, text)?.unwrap_or(false))
}

// initialize's own level block: the CLI flags, then LITELLM_LOG when both are false
fn level_plan(values: &CliValues, environment: &BTreeMap<String, String>) -> LevelPlan {
    if values.detailed_debug == Some(true) {
        return LevelPlan {
            package: Some(LogLevel::Debug),
            router: Some(LogLevel::Debug),
            proxy: Some(LogLevel::Debug),
        };
    }
    if values.debug == Some(true) {
        return LevelPlan {
            package: Some(LogLevel::Info),
            router: Some(LogLevel::Info),
            proxy: Some(LogLevel::Info),
        };
    }
    let litellm_log = environment
        .get(LOG_LEVEL_VARIABLE)
        .map_or("", String::as_str);
    if litellm_log.eq_ignore_ascii_case("INFO") {
        return LevelPlan {
            package: Some(LogLevel::Info),
            router: Some(LogLevel::Info),
            proxy: Some(LogLevel::Info),
        };
    }
    if litellm_log.eq_ignore_ascii_case("DEBUG") {
        return LevelPlan {
            package: Some(LogLevel::Debug),
            router: Some(LogLevel::Debug),
            proxy: Some(LogLevel::Debug),
        };
    }
    LevelPlan {
        package: None,
        router: None,
        proxy: None,
    }
}
