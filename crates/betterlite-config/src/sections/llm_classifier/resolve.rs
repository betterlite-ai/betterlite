use crate::loader::{ConfigError, EnvironmentLookup};
use crate::raw::RawNumber;
use crate::resolve::{parse_float, resolve_number, resolve_string};

use super::{
    ClassifierFallback, ClassifierType, Config, DEFAULT_CIRCUIT_BREAKER_COOLDOWN_SECONDS,
    DEFAULT_CIRCUIT_BREAKER_ENABLED, DEFAULT_CLASSIFIER_FALLBACK, DEFAULT_CLASSIFIER_TYPE,
    DEFAULT_TIMEOUT_MS, DEFAULT_VISION_ENABLED, DEFAULT_VISION_MAX_IMAGES, LlmConfig, PATH_ROOT,
    RawFlag, RawLlmConfig, RawRouterConfig, RawVisionConfig, ReasoningEffort, Rubric, VisionConfig,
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
    let classifier_type = declared_text(raw.classifier_type, &type_path, lookup)?
        .map(|text| parse_classifier_type(&text, &type_path))
        .transpose()?
        .unwrap_or(DEFAULT_CLASSIFIER_TYPE);
    let classifier_fallback = declared_text(raw.classifier_fallback, &fallback_path, lookup)?
        .map(|text| parse_classifier_fallback(&text, &fallback_path))
        .transpose()?
        .unwrap_or(DEFAULT_CLASSIFIER_FALLBACK);
    let classifier_llm_config = raw
        .classifier_llm_config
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
    let model =
        declared_text(raw.model, &model_path, lookup)?.ok_or_else(|| invalid(&model_path))?;
    let vision = vision_config(
        raw.vision.unwrap_or_default(),
        &format!("{prefix}.vision"),
        lookup,
    )?;
    let reasoning_path = format!("{prefix}.reasoning_effort");
    let reasoning_effort = declared_text(raw.reasoning_effort, &reasoning_path, lookup)?
        .map(|text| parse_reasoning_effort(&text, &reasoning_path))
        .transpose()?;
    let timeout_path = format!("{prefix}.timeout_ms");
    let timeout_ms =
        declared_count(raw.timeout_ms, &timeout_path, lookup)?.unwrap_or(DEFAULT_TIMEOUT_MS);
    let enabled_path = format!("{prefix}.circuit_breaker_enabled");
    let circuit_breaker_enabled = declared_flag(
        raw.circuit_breaker_enabled,
        &enabled_path,
        lookup,
        DEFAULT_CIRCUIT_BREAKER_ENABLED,
    )?;
    let cooldown_path = format!("{prefix}.circuit_breaker_cooldown_seconds");
    let cooldown = declared_seconds(raw.circuit_breaker_cooldown_seconds, &cooldown_path, lookup)?;
    let rubric_path = format!("{prefix}.classification_rubric");
    let classification_rubric = declared_text(raw.classification_rubric, &rubric_path, lookup)?
        .map(|text| parse_rubric(&text, &rubric_path))
        .transpose()?;
    let prompt_path = format!("{prefix}.system_prompt");
    let system_prompt = declared_text(raw.system_prompt, &prompt_path, lookup)?;
    if let Some(prompt) = &system_prompt {
        if prompt.trim().is_empty() {
            return Err(invalid(&prompt_path));
        }
        if classification_rubric.is_some() {
            return Err(invalid(&prompt_path));
        }
    }
    Ok(LlmConfig {
        model,
        vision,
        reasoning_effort,
        timeout_ms,
        circuit_breaker_enabled,
        circuit_breaker_cooldown_seconds: cooldown
            .unwrap_or(DEFAULT_CIRCUIT_BREAKER_COOLDOWN_SECONDS),
        classification_rubric,
        system_prompt,
    })
}

fn vision_config<L>(
    raw: RawVisionConfig,
    prefix: &str,
    lookup: &L,
) -> Result<VisionConfig, ConfigError>
where
    L: EnvironmentLookup,
{
    let enabled_path = format!("{prefix}.enabled");
    let enabled = declared_flag(raw.enabled, &enabled_path, lookup, DEFAULT_VISION_ENABLED)?;
    let images_path = format!("{prefix}.max_images");
    let max_images = declared_count(raw.max_images, &images_path, lookup)?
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

// a string the proxy resolves once here; an empty os.environ value counts as unset
fn declared_text<L>(
    value: Option<String>,
    path: &str,
    lookup: &L,
) -> Result<Option<String>, ConfigError>
where
    L: EnvironmentLookup,
{
    let Some(text) = value else {
        return Ok(None);
    };
    let from_environment = text.starts_with(ENV_MARKER);
    let resolved = resolve_string(text, path, lookup)?;
    if from_environment && resolved.is_empty() {
        return Ok(None);
    }
    Ok(Some(resolved))
}

// a quoted count is text to the declared int; only an os.environ reference may be text
fn declared_count<L>(
    value: Option<RawNumber>,
    path: &str,
    lookup: &L,
) -> Result<Option<u64>, ConfigError>
where
    L: EnvironmentLookup,
{
    if let Some(RawNumber::Text(text)) = &value
        && !text.starts_with(ENV_MARKER)
    {
        return Err(invalid(path));
    }
    resolve_number(value, path, lookup, parse_count)
}

// a positive, finite number of seconds; zero and NaN are refused as the declaration's gt bound does
fn declared_seconds<L>(
    value: Option<RawNumber>,
    path: &str,
    lookup: &L,
) -> Result<Option<f64>, ConfigError>
where
    L: EnvironmentLookup,
{
    if let Some(RawNumber::Text(text)) = &value
        && !text.starts_with(ENV_MARKER)
    {
        return Err(invalid(path));
    }
    let seconds = resolve_number(value, path, lookup, parse_float)?;
    if seconds.is_some_and(|found| !found.is_finite() || found <= 0.0) {
        return Err(invalid(path));
    }
    Ok(seconds)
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

fn parse_classifier_type(text: &str, path: &str) -> Result<ClassifierType, ConfigError> {
    match text {
        "heuristic" => Ok(ClassifierType::Heuristic),
        "heuristic_v2" => Ok(ClassifierType::HeuristicV2),
        "llm" => Ok(ClassifierType::Llm),
        "capability" => Ok(ClassifierType::Capability),
        "llm_v2" => Ok(ClassifierType::LlmV2),
        "custom" => Ok(ClassifierType::Custom),
        "heuristic_first" => Ok(ClassifierType::HeuristicFirst),
        "hybrid" => Ok(ClassifierType::Hybrid),
        "jev" => Ok(ClassifierType::Jev),
        _ => Err(invalid(path)),
    }
}

fn parse_classifier_fallback(text: &str, path: &str) -> Result<ClassifierFallback, ConfigError> {
    match text {
        "heuristic" => Ok(ClassifierFallback::Heuristic),
        "default_model" => Ok(ClassifierFallback::DefaultModel),
        _ => Err(invalid(path)),
    }
}

fn parse_reasoning_effort(text: &str, path: &str) -> Result<ReasoningEffort, ConfigError> {
    match text {
        "none" => Ok(ReasoningEffort::NoReasoning),
        "minimal" => Ok(ReasoningEffort::Minimal),
        "low" => Ok(ReasoningEffort::Low),
        "medium" => Ok(ReasoningEffort::Medium),
        "high" => Ok(ReasoningEffort::High),
        "xhigh" => Ok(ReasoningEffort::XHigh),
        "max" => Ok(ReasoningEffort::Max),
        _ => Err(invalid(path)),
    }
}

fn parse_rubric(text: &str, path: &str) -> Result<Rubric, ConfigError> {
    match text {
        "legacy" => Ok(Rubric::Legacy),
        "agentic" => Ok(Rubric::Agentic),
        "chat" => Ok(Rubric::Chat),
        "business" => Ok(Rubric::Business),
        _ => Err(invalid(path)),
    }
}

fn invalid(path: &str) -> ConfigError {
    ConfigError::InvalidScalar {
        path: path.to_owned(),
        value: false,
    }
}
