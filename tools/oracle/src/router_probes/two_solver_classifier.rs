use betterlite_router::fuse_presets::ProfileText;
use betterlite_router::solver_math::six_decimals;
use betterlite_router::two_solver_classifier::config::{
    Calibration, Config, DEFAULT_CAPABLE_TIER, DEFAULT_EFFICIENT_TIER, DEFAULT_MAX_OUTPUT_TOKENS,
    ProbabilityCalibration, PromptVersion, ResponseFormat,
};
use betterlite_router::two_solver_classifier::decision::classify_reply;
use betterlite_router::two_solver_classifier::prompt::{response_format, system_prompt};
use serde::{Deserialize, Serialize};

use self::wire::{
    CalibrationInput, ConfigInput, ConfigOutcome, DecisionOutcome, Fields, Function,
    ProbabilityInput, Reply,
};
use crate::router_probes::ProbeOutput;
use crate::router_probes::error::OperationError;
use crate::router_probes::random::InjectedRandom;

mod wire;

const MAX_PADDED_BYTES: u64 = 0x0020_0000;

// the enum in mod.rs would otherwise carry every field of this payload inline in its largest variant
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Input(Box<wire::Payload>);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Output(Box<Fields>);

pub(crate) fn run(
    input: &Input,
    _random: &mut InjectedRandom<'_>,
) -> Result<ProbeOutput, OperationError> {
    let payload = &input.0;
    let mut fields = Fields::default();
    match payload.function {
        Function::ResponseFormat => {
            let mode = require(payload.mode.as_ref(), "mode")?;
            fields.response_format = Some(render_format(*mode)?);
        }
        Function::SystemPrompt => {
            let config = require(payload.config.as_ref(), "config")?;
            let efficient_model = require(payload.efficient_model.as_deref(), "efficient_model")?;
            let capable_model = require(payload.capable_model.as_deref(), "capable_model")?;
            fields.system_prompt = Some(render_prompt(config, efficient_model, capable_model)?);
        }
        Function::Evaluate => {
            let config = require(payload.config.as_ref(), "config")?;
            let reply = require(payload.reply.as_ref(), "reply")?;
            fields.decision = Some(evaluate(config, reply)?);
        }
        Function::ValidateConfig => {
            let config = require(payload.config.as_ref(), "config")?;
            fields.config = Some(validate_config(config)?);
        }
    }
    Ok(ProbeOutput::TwoSolverClassifier(Output(Box::new(fields))))
}

fn require<'value, T>(value: Option<&'value T>, name: &str) -> Result<&'value T, OperationError> {
    value.ok_or_else(|| OperationError::InvalidRequest {
        message: format!("{name} is required for this function"),
    })
}

fn request_error(source: impl std::fmt::Display) -> OperationError {
    OperationError::InvalidRequest {
        message: source.to_string(),
    }
}

fn render_format(mode: ResponseFormat) -> Result<String, OperationError> {
    let body = response_format(mode).map_err(request_error)?;
    serde_json::to_string(&body).map_err(request_error)
}

fn render_prompt(
    input: &ConfigInput,
    efficient_model: &str,
    capable_model: &str,
) -> Result<String, OperationError> {
    let Some(drafted) = draft_config(input)? else {
        return Err(request_error("the config is invalid"));
    };
    let config = drafted.validate().map_err(request_error)?;
    system_prompt(&config, efficient_model, capable_model).map_err(request_error)
}

fn reply_bytes(reply: &Reply) -> Result<Vec<u8>, OperationError> {
    match reply {
        Reply::Text { content } => Ok(content.as_bytes().to_vec()),
        Reply::Padded {
            content,
            pad,
            pad_len,
        } => {
            if pad.is_empty() || !pad.is_ascii() || *pad_len > MAX_PADDED_BYTES {
                return Err(OperationError::InvalidRequest {
                    message: "a padded reply needs an ASCII pad and at most 2097152 pad bytes"
                        .to_owned(),
                });
            }
            let count =
                usize::try_from(*pad_len).map_err(|_error| OperationError::InvalidRequest {
                    message: format!("pad_len {pad_len} does not fit this platform"),
                })?;
            let mut builder = content.clone();
            builder.push_str(&pad.repeat(count));
            Ok(builder.into_bytes())
        }
    }
}

fn number(text: &str, field: &str) -> Result<f64, OperationError> {
    text.parse::<f64>()
        .map_err(|_error| OperationError::InvalidRequest {
            message: format!("{field} is not a number: {text}"),
        })
}

fn number_opt(value: &Option<String>, field: &str) -> Result<Option<f64>, OperationError> {
    value.as_deref().map(|text| number(text, field)).transpose()
}

fn tier(value: &Option<String>, default: &str) -> String {
    value.clone().unwrap_or_else(|| default.to_owned())
}

fn profile(text: &Option<String>) -> Option<Option<ProfileText>> {
    match text {
        None => Some(None),
        Some(value) => ProfileText::try_from(value.clone()).ok().map(Some),
    }
}

fn profiles(
    input: &ConfigInput,
) -> Option<(
    Option<ProfileText>,
    Option<ProfileText>,
    Option<ProfileText>,
)> {
    Some((
        profile(&input.efficient_profile)?,
        profile(&input.capable_profile)?,
        profile(&input.harness)?,
    ))
}

fn probability(
    input: &ProbabilityInput,
    prefix: &str,
) -> Result<ProbabilityCalibration, OperationError> {
    Ok(ProbabilityCalibration {
        slope: number(&input.slope, &format!("{prefix}.slope"))?,
        intercept: number(&input.intercept, &format!("{prefix}.intercept"))?,
    })
}

fn calibration(input: &CalibrationInput) -> Result<Option<Calibration>, OperationError> {
    let Ok(prompt_version) = PromptVersion::parse(&input.prompt_version) else {
        return Ok(None);
    };
    Ok(Some(Calibration {
        version: input.version.clone(),
        prompt_version,
        efficient: probability(&input.efficient, "calibration.efficient")?,
        capable: probability(&input.capable, "calibration.capable")?,
    }))
}

fn output_tokens(value: Option<i64>) -> Option<u32> {
    match value {
        None => Some(DEFAULT_MAX_OUTPUT_TOKENS),
        Some(tokens) => u32::try_from(tokens).ok(),
    }
}

fn draft_config(input: &ConfigInput) -> Result<Option<Config>, OperationError> {
    let Some((efficient_profile, capable_profile, harness)) = profiles(input) else {
        return Ok(None);
    };
    let calibration = match input.calibration.as_ref().map(calibration).transpose()? {
        Some(Some(calibration)) => Some(calibration),
        Some(None) => return Ok(None),
        None => None,
    };
    let Some(max_quality_gap) = number_opt(&input.max_quality_gap, "max_quality_gap")? else {
        return Ok(None);
    };
    let Some(max_output_tokens) = output_tokens(input.max_output_tokens) else {
        return Ok(None);
    };
    Ok(Some(Config {
        efficient_tier: tier(&input.efficient_tier, DEFAULT_EFFICIENT_TIER),
        capable_tier: tier(&input.capable_tier, DEFAULT_CAPABLE_TIER),
        efficient_profile,
        capable_profile,
        harness,
        efficient_profile_preset: input.efficient_profile_preset.clone(),
        capable_profile_preset: input.capable_profile_preset.clone(),
        harness_preset: input.harness_preset.clone(),
        max_quality_gap,
        max_output_tokens,
        response_format: input.response_format.unwrap_or_default(),
        calibration,
    }))
}

fn evaluate(config: &ConfigInput, reply: &Reply) -> Result<DecisionOutcome, OperationError> {
    let Some(drafted) = draft_config(config)? else {
        return Ok(DecisionOutcome::InvalidConfig);
    };
    let Ok(checked) = drafted.validate() else {
        return Ok(DecisionOutcome::InvalidConfig);
    };
    let outcome = classify_reply(&checked, &reply_bytes(reply)?);
    Ok(match outcome.decision {
        Some(decision) => DecisionOutcome::Routed {
            tier: outcome.tier,
            use_efficient: decision.use_efficient(),
            efficient: six_decimals(decision.efficient),
            capable: six_decimals(decision.capable),
            max_quality_gap: six_decimals(decision.max_quality_gap),
            calibration_version: decision.calibration_version,
            signals: outcome.signals,
            cause: outcome.cause,
        },
        None => DecisionOutcome::Fallback {
            tier: outcome.tier,
            signals: outcome.signals,
            cause: outcome.cause,
        },
    })
}

fn validate_config(input: &ConfigInput) -> Result<ConfigOutcome, OperationError> {
    let Some(drafted) = draft_config(input)? else {
        return Ok(ConfigOutcome::Invalid);
    };
    let Ok(checked) = drafted.validate() else {
        return Ok(ConfigOutcome::Invalid);
    };
    let Ok(texts) = checked.profile_texts() else {
        return Ok(ConfigOutcome::Invalid);
    };
    Ok(ConfigOutcome::Valid {
        efficient_tier: checked.efficient_tier.clone(),
        capable_tier: checked.capable_tier.clone(),
        max_quality_gap: six_decimals(checked.max_quality_gap),
        max_output_tokens: checked.max_output_tokens,
        response_format: checked.response_format,
        calibration_version: checked
            .calibration
            .as_ref()
            .map(|calibration| calibration.version.clone()),
        profile_texts: vec![
            texts.efficient.as_ref().to_owned(),
            texts.capable.as_ref().to_owned(),
            texts.harness.as_ref().to_owned(),
        ],
    })
}
