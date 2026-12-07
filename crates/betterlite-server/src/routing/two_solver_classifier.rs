use betterlite_config::sections::two_solver_classifier as section;
use betterlite_router::fuse_presets::ProfileText;
use betterlite_router::two_solver_classifier::config::{
    Calibration, Config, ProbabilityCalibration, PromptVersion, ResponseFormat,
};
use betterlite_router::two_solver_classifier::error::TwoSolverError;

mod tests;

pub fn router_config(configured: &section::Config) -> Result<Config, TwoSolverError> {
    let response_format = match configured.response_format {
        section::ResponseFormat::JsonSchema => ResponseFormat::JsonSchema,
        section::ResponseFormat::JsonObject => ResponseFormat::JsonObject,
    };
    Config {
        efficient_tier: configured.efficient_tier.clone(),
        capable_tier: configured.capable_tier.clone(),
        efficient_profile: profile(configured.efficient_profile.as_ref())?,
        capable_profile: profile(configured.capable_profile.as_ref())?,
        harness: profile(configured.harness.as_ref())?,
        efficient_profile_preset: configured.efficient_profile_preset.clone(),
        capable_profile_preset: configured.capable_profile_preset.clone(),
        harness_preset: configured.harness_preset.clone(),
        max_quality_gap: configured.max_quality_gap,
        max_output_tokens: configured.max_output_tokens,
        response_format,
        calibration: configured
            .calibration
            .as_ref()
            .map(calibration)
            .transpose()?,
    }
    .validate()
}

pub fn deployment_configs(
    settings: &section::Settings,
) -> Result<Vec<Option<Config>>, TwoSolverError> {
    settings
        .deployments
        .iter()
        .map(|deployment| deployment.as_ref().map(router_config).transpose())
        .collect()
}

fn profile(text: Option<&String>) -> Result<Option<ProfileText>, TwoSolverError> {
    text.cloned()
        .map(ProfileText::try_from)
        .transpose()
        .map_err(TwoSolverError::FusePresets)
}

fn calibration(configured: &section::Calibration) -> Result<Calibration, TwoSolverError> {
    let prompt_version = PromptVersion::parse(&configured.prompt_version)?;
    Ok(Calibration {
        version: configured.version.clone(),
        prompt_version,
        efficient: probability_calibration(configured.efficient),
        capable: probability_calibration(configured.capable),
    })
}

const fn probability_calibration(
    configured: section::ProbabilityCalibration,
) -> ProbabilityCalibration {
    ProbabilityCalibration {
        slope: configured.slope,
        intercept: configured.intercept,
    }
}
