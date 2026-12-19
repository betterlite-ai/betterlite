use serde::Deserialize;

use crate::loader::{ConfigError, EnvironmentLookup};
use crate::raw::RawNumber;
use crate::resolve::{parse_float, parse_integer, resolve_number, resolve_string};
use crate::sections::Section;

mod tests;

const DEFAULT_EFFICIENT_TIER: &str = "SIMPLE";
const DEFAULT_CAPABLE_TIER: &str = "REASONING";
const DEFAULT_MAX_OUTPUT_TOKENS: u32 = 1024;
const PATH_ROOT: &str = "litellm_params.complexity_router_config.llm_v2_config";

#[derive(Debug, Default, Deserialize)]
pub struct Raw {
    #[serde(default)]
    model_list: Vec<RawDeployment>,
}

#[derive(Debug, Default, Deserialize)]
struct RawDeployment {
    #[serde(default)]
    litellm_params: RawParams,
}

#[derive(Debug, Default, Deserialize)]
struct RawParams {
    #[serde(default)]
    complexity_router_config: Option<RawRouterConfig>,
}

// ComplexityRouterConfig is extra=allow, so its other keys are left for the sections that own them
#[derive(Debug, Default, Deserialize)]
struct RawRouterConfig {
    #[serde(default)]
    llm_v2_config: Option<RawLlmV2>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawLlmV2 {
    efficient_tier: Option<String>,
    capable_tier: Option<String>,
    efficient_profile: Option<String>,
    capable_profile: Option<String>,
    harness: Option<String>,
    efficient_profile_preset: Option<String>,
    capable_profile_preset: Option<String>,
    harness_preset: Option<String>,
    max_quality_gap: Option<RawNumber>,
    max_output_tokens: Option<RawNumber>,
    response_format: Option<ResponseFormat>,
    calibration: Option<RawCalibration>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCalibration {
    version: String,
    prompt_version: String,
    efficient: RawProbabilityCalibration,
    capable: RawProbabilityCalibration,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawProbabilityCalibration {
    slope: RawNumber,
    intercept: RawNumber,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResponseFormat {
    #[default]
    JsonSchema,
    JsonObject,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ProbabilityCalibration {
    pub slope: f64,
    pub intercept: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Calibration {
    pub version: String,
    pub prompt_version: String,
    pub efficient: ProbabilityCalibration,
    pub capable: ProbabilityCalibration,
}

// LLMV2Config with env references resolved once, at load
#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub efficient_tier: String,
    pub capable_tier: String,
    pub efficient_profile: Option<String>,
    pub capable_profile: Option<String>,
    pub harness: Option<String>,
    pub efficient_profile_preset: Option<String>,
    pub capable_profile_preset: Option<String>,
    pub harness_preset: Option<String>,
    pub max_quality_gap: f64,
    pub max_output_tokens: u32,
    pub response_format: ResponseFormat,
    pub calibration: Option<Calibration>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Settings {
    // index-aligned with model_list; None when the deployment configures no llm_v2 classifier
    pub deployments: Vec<Option<Config>>,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, lookup: &L) -> Result<Self::Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let mut deployments = Vec::with_capacity(self.model_list.len());
        for (index, deployment) in self.model_list.into_iter().enumerate() {
            let configured = deployment
                .litellm_params
                .complexity_router_config
                .and_then(|router| router.llm_v2_config);
            deployments.push(
                configured
                    .map(|settings| settings.resolve(index, lookup))
                    .transpose()?,
            );
        }
        Ok(Settings { deployments })
    }
}

// the text settings of LLMV2Config, resolved from their raw values
struct Texts {
    efficient_tier: String,
    capable_tier: String,
    efficient_profile: Option<String>,
    capable_profile: Option<String>,
    harness: Option<String>,
    efficient_profile_preset: Option<String>,
    capable_profile_preset: Option<String>,
    harness_preset: Option<String>,
}

impl RawLlmV2 {
    fn resolve<L>(self, index: usize, lookup: &L) -> Result<Config, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let prefix = format!("model_list.{index}.{PATH_ROOT}");
        let texts = self.texts(&prefix, lookup)?;
        let gap_path = format!("{prefix}.max_quality_gap");
        let max_quality_gap = resolve_number(self.max_quality_gap, &gap_path, lookup, parse_float)?
            .ok_or_else(|| invalid_scalar(&gap_path))?;
        let max_output_tokens = resolve_number(
            self.max_output_tokens,
            &format!("{prefix}.max_output_tokens"),
            lookup,
            parse_integer,
        )?
        .unwrap_or(DEFAULT_MAX_OUTPUT_TOKENS);
        let calibration = self
            .calibration
            .map(|settings| settings.resolve(&prefix, lookup))
            .transpose()?;
        Ok(Config {
            efficient_tier: texts.efficient_tier,
            capable_tier: texts.capable_tier,
            efficient_profile: texts.efficient_profile,
            capable_profile: texts.capable_profile,
            harness: texts.harness,
            efficient_profile_preset: texts.efficient_profile_preset,
            capable_profile_preset: texts.capable_profile_preset,
            harness_preset: texts.harness_preset,
            max_quality_gap,
            max_output_tokens,
            response_format: self.response_format.unwrap_or_default(),
            calibration,
        })
    }

    fn texts<L>(&self, root: &str, env: &L) -> Result<Texts, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let raw = [
            ("efficient_tier", self.efficient_tier.as_deref()),
            ("capable_tier", self.capable_tier.as_deref()),
            ("efficient_profile", self.efficient_profile.as_deref()),
            ("capable_profile", self.capable_profile.as_deref()),
            ("harness", self.harness.as_deref()),
            (
                "efficient_profile_preset",
                self.efficient_profile_preset.as_deref(),
            ),
            (
                "capable_profile_preset",
                self.capable_profile_preset.as_deref(),
            ),
            ("harness_preset", self.harness_preset.as_deref()),
        ];
        let mut resolved = Vec::with_capacity(raw.len());
        for (key, value) in raw {
            resolved.push(text(value, root, key, env)?);
        }
        let mut fields = resolved.into_iter();
        Ok(Texts {
            efficient_tier: fields
                .next()
                .flatten()
                .unwrap_or_else(|| DEFAULT_EFFICIENT_TIER.to_owned()),
            capable_tier: fields
                .next()
                .flatten()
                .unwrap_or_else(|| DEFAULT_CAPABLE_TIER.to_owned()),
            efficient_profile: fields.next().flatten(),
            capable_profile: fields.next().flatten(),
            harness: fields.next().flatten(),
            efficient_profile_preset: fields.next().flatten(),
            capable_profile_preset: fields.next().flatten(),
            harness_preset: fields.next().flatten(),
        })
    }
}

impl RawCalibration {
    fn resolve<L>(self, prefix: &str, lookup: &L) -> Result<Calibration, ConfigError>
    where
        L: EnvironmentLookup,
    {
        let root = format!("{prefix}.calibration");
        Ok(Calibration {
            version: resolve_string(self.version, &format!("{root}.version"), lookup)?,
            prompt_version: resolve_string(
                self.prompt_version,
                &format!("{root}.prompt_version"),
                lookup,
            )?,
            efficient: probability_calibration(
                self.efficient,
                &format!("{root}.efficient"),
                lookup,
            )?,
            capable: probability_calibration(self.capable, &format!("{root}.capable"), lookup)?,
        })
    }
}

// a calibration coefficient has no default, so an env reference resolving empty is invalid
fn probability_calibration<L>(
    raw: RawProbabilityCalibration,
    path: &str,
    lookup: &L,
) -> Result<ProbabilityCalibration, ConfigError>
where
    L: EnvironmentLookup,
{
    let slope_path = format!("{path}.slope");
    let intercept_path = format!("{path}.intercept");
    let slope = resolve_number(Some(raw.slope), &slope_path, lookup, parse_float)?
        .ok_or_else(|| invalid_scalar(&slope_path))?;
    let intercept = resolve_number(Some(raw.intercept), &intercept_path, lookup, parse_float)?
        .ok_or_else(|| invalid_scalar(&intercept_path))?;
    Ok(ProbabilityCalibration { slope, intercept })
}

// an env reference that resolves to an empty string counts as unset, as every other setting's does
fn text<L>(
    value: Option<&str>,
    root: &str,
    key: &str,
    env: &L,
) -> Result<Option<String>, ConfigError>
where
    L: EnvironmentLookup,
{
    let Some(raw) = value else {
        return Ok(None);
    };
    let from_environment = raw.starts_with("os.environ/");
    let resolved = resolve_string(raw.to_owned(), &format!("{root}.{key}"), env)?;
    if from_environment && resolved.trim().is_empty() {
        return Ok(None);
    }
    Ok(Some(resolved))
}

fn invalid_scalar(path: &str) -> ConfigError {
    ConfigError::InvalidScalar {
        path: path.to_owned(),
        value: false,
    }
}
