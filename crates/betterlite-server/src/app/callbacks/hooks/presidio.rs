use std::sync::Arc;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::error::GuardrailParamsError;
use betterlite_config::sections::guardrail_params::opaque::OpaqueParams;
use betterlite_config::sections::guardrail_params::params::LitellmParams;
use betterlite_server_guardrails::guardrail_dispatch::callback::LiveCallback;
use betterlite_server_guardrails::guardrail_dispatch::legacy_presidio::{
    LegacyPresidio, LegacyPresidioError, legacy_presidio,
};

use super::HookArgs;
use crate::state::ServerState;

#[derive(Debug, thiserror::Error)]
pub enum BuildError {
    #[error("the presidio callback arguments are invalid: {0}")]
    Params(GuardrailParamsError),
    #[error(transparent)]
    Callback(#[from] LegacyPresidioError),
    // the logging pipeline runs held guardrails' logging hooks only, so a logging_only callback would log the raw PII it claims to mask
    #[error(
        "presidio with logging_only cannot start as a proxy callback: betterlite runs no proxy callback's logging hook, so the logged copy would keep the PII; a presidio guardrail with mode logging_only masks it"
    )]
    LoggingOnly,
}

// the presidio arm of initialize_callbacks_on_proxy, over the held Presidio class's construction
pub async fn build(
    state: &ServerState,
    args: HookArgs<'_>,
) -> Result<Arc<LiveCallback>, BuildError> {
    let legacy = LegacyPresidio {
        params: litellm_params(args).map_err(BuildError::Params)?,
        logging_only: logging_only(state, args),
    };
    if legacy.logging_only {
        return Err(BuildError::LoggingOnly);
    }
    let ports = state.shared.guardrails.classes.ports();
    Ok(legacy_presidio(ports, &legacy).await?)
}

// B3662's params over the args map: the constructor takes no mode, and every key it does not name is a kwarg it ignores
fn litellm_params(args: HookArgs<'_>) -> Result<LitellmParams, GuardrailParamsError> {
    let mut fields = args.cloned().unwrap_or_default();
    fields.insert(
        "guardrail".to_owned(),
        GuardrailValue::Text("presidio".to_owned()),
    );
    fields.insert("mode".to_owned(), GuardrailValue::Array(Vec::new()));
    // straight from the map: arbitrary_precision makes the untagged GuardrailValue misread a float read back from JSON text
    LitellmParams::try_from(OpaqueParams(fields))
}

// {"logging_only": presidio_logging_only, **params}: a logging_only key in the args replaces the setting, and only True turns it on
fn logging_only(state: &ServerState, args: HookArgs<'_>) -> bool {
    let setting = state.config.sections.presidio_runtime.presidio_logging_only == Some(true);
    args.and_then(|fields| fields.get("logging_only"))
        .map_or(setting, |value| {
            matches!(value, GuardrailValue::Boolean(true))
        })
}
