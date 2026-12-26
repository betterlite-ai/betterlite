use std::sync::Arc;

use betterlite_config::sections::guardrail_params::mode::LitellmParamsMode;
use betterlite_config::sections::guardrail_params::params::LitellmParams;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::error::GuardrailBaseError;
use betterlite_guardrails::guardrail_base::settings::{GuardrailSettings, GuardrailSwitches};
use betterlite_guardrails::guardrail_initializers::error::InitializerError;
use betterlite_guardrails::guardrail_initializers::presidio::legacy_presidio_args;
use betterlite_guardrails::guardrail_registry::build::PRESIDIO_HOOKS;
use betterlite_guardrails::guardrail_registry::callback::CallbackScoping;
use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;

use super::callback::LiveCallback;
use super::ports::ClassPorts;

mod tests;

const LOGGING_ONLY_HOOK: &str = "logging_only";

// _OPTIONAL_PresidioPIIMasking(**{"logging_only": presidio_logging_only, **callback_specific_params["presidio"]})
pub struct LegacyPresidio {
    pub params: LitellmParams,
    pub logging_only: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum LegacyPresidioError {
    #[error("the presidio callback arguments are invalid: {0}")]
    Args(#[from] InitializerError),
    // CustomGuardrail's own event_hook text, which LiteLLM raises at startup
    #[error(transparent)]
    Settings(#[from] GuardrailBaseError),
    #[error("presidio cannot start: {0}")]
    Build(#[from] Box<ClassBuildError>),
}

// the roleless callback over the held class's PresidioGuard construction; only logging_only sets an event hook, as the constructor does
pub async fn legacy_presidio(
    ports: &ClassPorts,
    legacy: &LegacyPresidio,
) -> Result<Arc<LiveCallback>, LegacyPresidioError> {
    let args = legacy_presidio_args(&legacy.params)?;
    // the constructor hands CustomGuardrail no name, default_on or timeout, so they keep its defaults
    let settings = GuardrailSettings {
        guardrail_name: None,
        supported_event_hooks: Some(PRESIDIO_HOOKS.to_vec()),
        event_hook: legacy
            .logging_only
            .then(|| LitellmParamsMode::One(LOGGING_ONLY_HOOK.to_owned())),
        default_on: false,
        mask_request_content: false,
        mask_response_content: false,
        violation_message_template: None,
        end_session_after_n_fails: None,
        on_violation: None,
        realtime_violation_message: None,
        on_sensitive_data: None,
        sensitive_data_route_to_model: None,
        sticky_session_routing: true,
        run_in_parallel: false,
        scan_raw_request: false,
        only_scan_new_messages: false,
        timeout: None,
        switches: GuardrailSwitches::default(),
    };
    let base = GuardrailBase::new(settings, ports.strict_modes)?;
    let live = ports
        .presidio(&args, base.clone(), None, legacy.logging_only)
        .await
        .map_err(Box::new)?;
    Ok(Arc::new(ports.live_callback(
        live,
        base,
        CallbackScoping::default(),
    )))
}
