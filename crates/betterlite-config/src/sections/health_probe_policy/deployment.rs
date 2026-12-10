use betterlite_models::model_registration::JsonObject;
use serde::Deserialize;
use serde::de::IgnoredAny;

use crate::loader::ConfigError;

const MODE_KEY: &str = "mode";
const TIMEOUT_KEY: &str = "health_check_timeout";
const DISABLE_BACKGROUND_KEY: &str = "disable_background_health_check";
const PARAMS_KEY: &str = "health_check_params";
const MODEL_KEY: &str = "health_check_model";
const MAX_TOKENS_KEY: &str = "health_check_max_tokens";
const MAX_TOKENS_REASONING_KEY: &str = "health_check_max_tokens_reasoning";
const MAX_TOKENS_NON_REASONING_KEY: &str = "health_check_max_tokens_non_reasoning";
const SUPPORTS_MAX_TOKENS_KEY: &str = "health_check_supports_max_tokens";
const REASONING_EFFORT_KEY: &str = "health_check_reasoning_effort";
const VOICE_KEY: &str = "health_check_voice";

#[derive(Debug, Default, Deserialize)]
pub(super) struct RawDeployment {
    // absent and null both leave the deployment with no probe overrides
    model_info: Option<RawInfo>,
}

// the probe reads these keys from each deployment's model_info map, under LiteLLM's names
#[derive(Debug, Default, Deserialize)]
struct RawInfo {
    mode: Option<RawValue<String>>,
    #[serde(rename = "health_check_timeout")]
    timeout: Option<RawValue<f64>>,
    #[serde(rename = "disable_background_health_check")]
    background: Option<RawValue<bool>>,
    #[serde(rename = "health_check_params")]
    params: Option<RawValue<JsonObject>>,
    #[serde(rename = "health_check_model")]
    model: Option<RawValue<String>>,
    #[serde(rename = "health_check_max_tokens")]
    max_tokens: Option<RawValue<i64>>,
    #[serde(rename = "health_check_max_tokens_reasoning")]
    reasoning: Option<RawValue<i64>>,
    #[serde(rename = "health_check_max_tokens_non_reasoning")]
    non_reasoning: Option<RawValue<i64>>,
    #[serde(rename = "health_check_supports_max_tokens")]
    supports_max_tokens: Option<RawValue<bool>>,
    #[serde(rename = "health_check_reasoning_effort")]
    reasoning_effort: Option<RawValue<String>>,
    #[serde(rename = "health_check_voice")]
    voice: Option<RawValue<String>>,
}

// a key's declared type: the value when it parses as T, anything else names its dotted path
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub(super) enum RawValue<T> {
    Value(T),
    Other(IgnoredAny),
}

// the per-deployment model_info keys the probe reads; a value stays as configured, null included
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Deployment {
    pub mode: Option<String>,
    pub timeout: Option<f64>,
    pub background_disabled: Option<bool>,
    pub params: Option<JsonObject>,
    pub model: Option<String>,
    pub max_tokens: Option<i64>,
    pub max_tokens_reasoning: Option<i64>,
    pub max_tokens_non_reasoning: Option<i64>,
    pub supports_max_tokens: Option<bool>,
    pub reasoning_effort: Option<String>,
    pub voice: Option<String>,
}

impl RawDeployment {
    pub(super) fn convert(self, index: usize) -> Result<Deployment, ConfigError> {
        let base = format!("model_list.{index}.model_info");
        let RawInfo {
            mode,
            timeout,
            background,
            params,
            model,
            max_tokens,
            reasoning,
            non_reasoning,
            supports_max_tokens,
            reasoning_effort,
            voice,
        } = self.model_info.unwrap_or_default();
        Ok(Deployment {
            mode: read(mode, &base, MODE_KEY)?,
            timeout: read(timeout, &base, TIMEOUT_KEY)?,
            background_disabled: read(background, &base, DISABLE_BACKGROUND_KEY)?,
            params: read(params, &base, PARAMS_KEY)?,
            model: read(model, &base, MODEL_KEY)?,
            max_tokens: read(max_tokens, &base, MAX_TOKENS_KEY)?,
            max_tokens_reasoning: read(reasoning, &base, MAX_TOKENS_REASONING_KEY)?,
            max_tokens_non_reasoning: read(non_reasoning, &base, MAX_TOKENS_NON_REASONING_KEY)?,
            supports_max_tokens: read(supports_max_tokens, &base, SUPPORTS_MAX_TOKENS_KEY)?,
            reasoning_effort: read(reasoning_effort, &base, REASONING_EFFORT_KEY)?,
            voice: read(voice, &base, VOICE_KEY)?,
        })
    }
}

pub(super) fn read<T>(
    value: Option<RawValue<T>>,
    base: &str,
    key: &str,
) -> Result<Option<T>, ConfigError> {
    let Some(raw) = value else {
        return Ok(None);
    };
    match raw {
        RawValue::Value(value) => Ok(Some(value)),
        RawValue::Other(_) => Err(ConfigError::InvalidScalar {
            path: format!("{base}.{key}"),
            value: false,
        }),
    }
}
