use std::str::FromStr;

use serde::de::DeserializeOwned;
use serde::de::value::{Error as ValueError, StrDeserializer};

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::raw::RawNumber;
use crate::resolve::{parse_float, resolve_number, resolve_string};

use super::{
    Config, DEFAULT_BREAKER_ENABLED, DEFAULT_CLASSIFIER_FALLBACK, DEFAULT_CLASSIFIER_TYPE,
    DEFAULT_COOLDOWN_SECONDS, DEFAULT_TIMEOUT_MS, DEFAULT_VISION_ENABLED,
    DEFAULT_VISION_MAX_IMAGES, LlmConfig, PATH_ROOT, RawFlag, RawLlmConfig, RawRouterConfig,
    RawVisionConfig, VisionConfig,
};

const ENV_MARKER: &str = "os.environ/";

// the three classifier_* keys of one deployment, normalized the way the section reads them
pub(super) fn router_config<L>(
    raw: RawRouterConfig,
    index: usize,
    lookup: &L,
) -> Result<Config, ConfigError>
where
    L: EnvironmentLookup,
{
    let prefix = format!("model_list.{index}.{PATH_ROOT}");
    let type_path = format!("{prefix}.classifier_type");
    let fallback_path = format!("{prefix}.classifier_fallback");
    let llm_path = format!("{prefix}.classifier_llm_config");
    let classifier_type = choice(raw.kind, &type_path, lookup)?.unwrap_or(DEFAULT_CLASSIFIER_TYPE);
    let classifier_fallback =
        choice(raw.fallback, &fallback_path, lookup)?.unwrap_or(DEFAULT_CLASSIFIER_FALLBACK);
    let classifier_llm_config = raw
        .llm_config
        .map(|llm| llm_config(llm, &llm_path, lookup))
        .transpose()?;
    if classifier_type.uses_llm() && classifier_llm_config.is_none() {
        return Err(invalid(&llm_path));
    }
    Ok(Config {
        classifier_type,
        classifier_llm_config,
        classifier_fallback,
    })
}

// ClassifierLLMConfig: model is required, every other key falls back to its declaration default
fn llm_config<L>(raw: RawLlmConfig, prefix: &str, lookup: &L) -> Result<LlmConfig, ConfigError>
where
    L: EnvironmentLookup,
{
    let model_path = format!("{prefix}.model");
    let model = choice(raw.model, &model_path, lookup)?.ok_or_else(|| invalid(&model_path))?;
    let vision = vision_config(raw.vision, prefix, lookup)?;
    let reasoning_path = format!("{prefix}.reasoning_effort");
    let reasoning_effort = choice(raw.reasoning_effort, &reasoning_path, lookup)?;
    let timeout_path = format!("{prefix}.timeout_ms");
    let timeout_ms = declared_number(raw.timeout_ms, &timeout_path, lookup, parse_timeout)?
        .unwrap_or(DEFAULT_TIMEOUT_MS);
    let breaker_path = format!("{prefix}.circuit_breaker_enabled");
    let circuit_breaker_enabled = declared_flag(
        raw.circuit_breaker_enabled,
        &breaker_path,
        lookup,
        DEFAULT_BREAKER_ENABLED,
    )?;
    let cooldown_path = format!("{prefix}.circuit_breaker_cooldown_seconds");
    let cooldown = declared_number(raw.cooldown_seconds, &cooldown_path, lookup, parse_float)?;
    if cooldown.is_some_and(|found| !found.is_finite() || found <= 0.0_f64) {
        return Err(invalid(&cooldown_path));
    }
    let rubric_path = format!("{prefix}.classification_rubric");
    let classification_rubric = choice(raw.classification_rubric, &rubric_path, lookup)?;
    let prompt_path = format!("{prefix}.system_prompt");
    let system_prompt: Option<String> = choice(raw.system_prompt, &prompt_path, lookup)?;
    if let Some(prompt) = &system_prompt
        && (prompt.trim().is_empty() || classification_rubric.is_some())
    {
        return Err(invalid(&prompt_path));
    }
    Ok(LlmConfig {
        model,
        vision,
        reasoning_effort,
        timeout_ms,
        circuit_breaker_enabled,
        cooldown_seconds: cooldown.unwrap_or(DEFAULT_COOLDOWN_SECONDS),
        classification_rubric,
        system_prompt,
    })
}

// ClassifierLLMConfig.vision: only inline data images are eligible
fn vision_config<L>(
    raw: Option<RawVisionConfig>,
    prefix: &str,
    lookup: &L,
) -> Result<VisionConfig, ConfigError>
where
    L: EnvironmentLookup,
{
    let vision_path = format!("{prefix}.vision");
    let raw_vision = raw.unwrap_or_default();
    let enabled_path = format!("{vision_path}.enabled");
    let enabled = declared_flag(
        raw_vision.enabled,
        &enabled_path,
        lookup,
        DEFAULT_VISION_ENABLED,
    )?;
    let images_path = format!("{vision_path}.max_images");
    let max_images = declared_number(raw_vision.max_images, &images_path, lookup, parse_count)?
        .map(|count| usize::try_from(count).map_err(|_source| invalid(&images_path)))
        .transpose()?
        .unwrap_or(DEFAULT_VISION_MAX_IMAGES);
    if max_images == 0 {
        return Err(invalid(&images_path));
    }
    Ok(VisionConfig {
        enabled,
        max_images,
    })
}

// a declared string resolved once here; an empty os.environ value counts as unset
fn choice<L, T>(value: Option<String>, path: &str, lookup: &L) -> Result<Option<T>, ConfigError>
where
    L: EnvironmentLookup,
    T: DeserializeOwned,
{
    let Some(text) = value else {
        return Ok(None);
    };
    let from_environment = text.starts_with(ENV_MARKER);
    let resolved = resolve_string(text, path, lookup)?;
    if from_environment && resolved.is_empty() {
        return Ok(None);
    }
    T::deserialize(StrDeserializer::<ValueError>::new(&resolved))
        .map(Some)
        .map_err(|_error| invalid(path))
}

// a quoted number is text to the declaration; only an os.environ reference may be text
fn declared_number<L, T>(
    value: Option<RawNumber>,
    path: &str,
    lookup: &L,
    parse: fn(&str, &str) -> Result<T, ConfigError>,
) -> Result<Option<T>, ConfigError>
where
    L: EnvironmentLookup,
    T: FromStr,
{
    if let Some(RawNumber::Text(text)) = &value
        && !text.starts_with(ENV_MARKER)
    {
        return Err(invalid(path));
    }
    resolve_number(value, path, lookup, parse)
}

// an os.environ/ reference resolves once here, and an empty variable counts as unset
fn declared_flag<L>(
    declared: Option<RawFlag>,
    path: &str,
    lookup: &L,
    default: bool,
) -> Result<bool, ConfigError>
where
    L: EnvironmentLookup,
{
    let Some(raw) = declared else {
        return Ok(default);
    };
    match raw {
        RawFlag::Literal(found) => Ok(found),
        RawFlag::Text(text) if !text.starts_with(ENV_MARKER) => Err(invalid(path)),
        RawFlag::Text(text) => {
            let name = text.strip_prefix(ENV_MARKER).unwrap_or(path).to_owned();
            let resolved = resolve_string(text, path, lookup)?;
            Ok(betterlite_env::flag(&name, &resolved)?.unwrap_or(default))
        }
    }
}

fn parse_count(text: &str, path: &str) -> Result<u64, ConfigError> {
    text.parse::<u64>()
        .map_err(|source| ConfigError::InvalidInteger {
            path: path.to_owned(),
            source,
        })
}

// ClassifierLLMConfig.timeout_ms is a signed int with no bound; a non-positive value times out at once
fn parse_timeout(text: &str, path: &str) -> Result<i64, ConfigError> {
    text.parse::<i64>()
        .map_err(|source| ConfigError::InvalidInteger {
            path: path.to_owned(),
            source,
        })
}

fn invalid(path: &str) -> ConfigError {
    ConfigError::InvalidScalar {
        path: path.to_owned(),
        value: false,
    }
}
