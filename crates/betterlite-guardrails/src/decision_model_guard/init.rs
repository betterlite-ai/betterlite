use std::collections::BTreeSet;
use std::num::NonZeroUsize;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::base::UnreachableFallback;
use betterlite_config::sections::guardrail_params::decision_check::{
    DecisionModelCheck, GuardrailChecks,
};
use betterlite_config::sections::guardrail_params::error::GuardrailParamsError;
use betterlite_config::sections::guardrail_params::mode::LitellmParamsMode;
use betterlite_config::sections::guardrail_params::params::LitellmParams;
use betterlite_models::decisions::MAX_DECISION_QUESTIONS;
use thiserror::Error;
use tokio::sync::Semaphore;

use crate::guardrail_base::error::GuardrailBaseError;
use crate::guardrail_base::hooks::validate_event_hook;
use crate::guardrail_base::settings::{GuardrailSettings, GuardrailSwitches};
use crate::hook_registry::hooks::supported_event_hooks;
use crate::hook_registry::spec::HookSettings;
use crate::hook_registry::wire::DECISION_MODEL;

mod tests;

const SWITCHES: GuardrailSwitches = GuardrailSwitches {
    use_native_during_call_hook: false,
    use_native_lifecycle_hooks: false,
    records_own_information: true,
    uses_apply_guardrail_interface: true,
    deny_text_on_error: false,
};

#[derive(Debug, Error)]
pub enum StartError {
    #[error("decision_model guardrail requires decision_model in litellm_params")]
    MissingModel,
    #[error("decision_model guardrail requires guardrail_name")]
    MissingName,
    #[error(
        "decision_model guardrail has invalid checks: expected a list of decision model checks"
    )]
    InvalidChecks,
    #[error("decision_model guardrail requires at least one check")]
    Empty,
    #[error(
        "decision_model guardrail supports at most {MAX_DECISION_QUESTIONS} checks, got {count}"
    )]
    TooMany { count: usize },
    #[error("decision_model guardrail check names must be unique")]
    Duplicate,
    #[error("decision_model guardrail streaming_end_of_stream_only must be a boolean")]
    InvalidEnd,
    #[error("decision_model guardrail streaming_sampling_rate must be an integer")]
    InvalidRate,
    #[error("decision_model guardrail streaming_sampling_rate must be at least 1")]
    LowRate,
    #[error(
        "decision_model guardrail max_concurrent_decision_calls exceeds the semaphore capacity"
    )]
    Capacity,
    #[error(transparent)]
    Params(#[from] GuardrailParamsError),
    #[error(transparent)]
    Hook(#[from] GuardrailBaseError),
}

#[derive(Debug, Clone)]
pub struct DecisionModelArgs {
    pub guardrail_name: String,
    pub decision_model: String,
    pub checks: Vec<DecisionModelCheck>,
    pub event_hook: LitellmParamsMode,
    pub default_on: bool,
    pub timeout: Option<f64>,
    pub unreachable_fallback: UnreachableFallback,
    pub max_input_chars: NonZeroUsize,
    pub max_concurrent_decision_calls: NonZeroUsize,
    pub streaming_end_of_stream_only: bool,
    pub streaming_sampling_rate: u64,
}

impl DecisionModelArgs {
    pub fn new(
        name: &str,
        model: &str,
        checks: Vec<DecisionModelCheck>,
    ) -> Result<Self, StartError> {
        let args = Self {
            guardrail_name: name.to_owned(),
            decision_model: model.to_owned(),
            checks,
            event_hook: LitellmParamsMode::One("pre_call".to_owned()),
            default_on: false,
            timeout: None,
            unreachable_fallback: UnreachableFallback::FailClosed,
            max_input_chars: NonZeroUsize::new(24_000).unwrap_or(NonZeroUsize::MIN),
            max_concurrent_decision_calls: NonZeroUsize::new(8).unwrap_or(NonZeroUsize::MIN),
            streaming_end_of_stream_only: false,
            streaming_sampling_rate: 5,
        };
        args.validate()?;
        Ok(args)
    }

    pub(super) fn validate(&self) -> Result<(), StartError> {
        if self.decision_model.is_empty() {
            return Err(StartError::MissingModel);
        }
        if self.guardrail_name.is_empty() {
            return Err(StartError::MissingName);
        }
        let count = self.checks.len();
        if self.checks.is_empty() {
            return Err(StartError::Empty);
        }
        if count > MAX_DECISION_QUESTIONS {
            return Err(StartError::TooMany { count });
        }
        let mut names = BTreeSet::new();
        if self.checks.iter().any(|check| !names.insert(&check.name)) {
            return Err(StartError::Duplicate);
        }
        if self.max_concurrent_decision_calls.get() > Semaphore::MAX_PERMITS {
            return Err(StartError::Capacity);
        }
        if self.streaming_sampling_rate == 0 {
            return Err(StartError::LowRate);
        }
        Ok(())
    }

    #[must_use]
    pub fn settings(&self) -> GuardrailSettings {
        let config = HookSettings {
            guardrail_name: self.guardrail_name.clone(),
            event_hook: self.event_hook.clone(),
            default_on: self.default_on,
            timeout: self.timeout,
        };
        config.into_settings(
            Some(supported_event_hooks(DECISION_MODEL).to_vec()),
            SWITCHES,
        )
    }
}

fn streaming(args: &mut DecisionModelArgs, params: &LitellmParams) -> Result<(), StartError> {
    let extra = &params.base.extra.0;
    match extra.get("streaming_end_of_stream_only") {
        None | Some(GuardrailValue::Null) => {}
        Some(GuardrailValue::Boolean(enabled)) => args.streaming_end_of_stream_only = *enabled,
        Some(_) => return Err(StartError::InvalidEnd),
    }
    args.streaming_sampling_rate = match extra.get("streaming_sampling_rate") {
        None | Some(GuardrailValue::Null) => args.streaming_sampling_rate,
        Some(GuardrailValue::SignedInteger(rate)) => {
            u64::try_from(*rate).map_err(|_negative| StartError::LowRate)?
        }
        Some(GuardrailValue::UnsignedInteger(rate)) => *rate,
        Some(_) => return Err(StartError::InvalidRate),
    };
    Ok(())
}

pub fn initialize_decision_model(
    params: &LitellmParams,
    guardrail_name: &str,
) -> Result<DecisionModelArgs, StartError> {
    let model = params
        .decision_model
        .as_deref()
        .filter(|name| !name.is_empty())
        .ok_or(StartError::MissingModel)?;
    let Some(GuardrailChecks::Decision(checks)) = &params.checks else {
        return Err(StartError::InvalidChecks);
    };
    let mut args = DecisionModelArgs::new(guardrail_name, model, checks.clone())?;
    let fields = &params.base.fields;
    args.event_hook.clone_from(&params.mode);
    if let Err(error @ GuardrailBaseError::UnknownEventHook { .. }) = validate_event_hook(
        Some(&params.mode),
        supported_event_hooks(DECISION_MODEL),
        &SWITCHES,
    ) {
        return Err(StartError::Hook(error));
    }
    args.default_on = fields.default_on.unwrap_or_default();
    args.timeout = fields.timeout;
    if matches!(
        params.base.sent_fields()?.get("unreachable_fallback"),
        Some(GuardrailValue::Text(_))
    ) {
        args.unreachable_fallback = fields.unreachable_fallback;
    }
    if let Some(size) = fields.max_input_chars {
        args.max_input_chars = NonZeroUsize::try_from(size).unwrap_or(NonZeroUsize::MAX);
    }
    if let Some(limit) = fields.max_concurrent_decision_calls {
        args.max_concurrent_decision_calls =
            NonZeroUsize::try_from(limit).map_err(|_overflow| StartError::Capacity)?;
    }
    streaming(&mut args, params)?;
    args.validate()?;
    Ok(args)
}
