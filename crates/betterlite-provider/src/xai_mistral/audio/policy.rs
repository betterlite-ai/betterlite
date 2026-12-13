use super::AudioError;
use crate::prepared::body::convert;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::openai_base_config::Object;

// transcription()'s own named arguments, its async switch and the proxy's call fields never reach a provider form
const INTERNAL_CALL_FIELDS: [&str; 6] = [
    "atranscription",
    "base_url",
    "litellm_call_id",
    "model",
    "timeout",
    "user",
];

// get_optional_params_transcription validates exactly these names against the provider's list
pub(super) const TRANSCRIPTION_PARAMS: [&str; 5] = [
    "language",
    "prompt",
    "response_format",
    "temperature",
    "timestamp_granularities",
];

pub(super) fn strip_call_fields(options: &mut Object) {
    for name in INTERNAL_CALL_FIELDS {
        options.remove(name);
    }
}

// utils.py pops the call's drop_params and reads it as _check_valid_arg's own flag
pub(super) fn take_call_drop(options: &mut Object) -> Result<Option<bool>, AudioError> {
    Ok(match options.remove("drop_params") {
        None => None,
        Some(value) if value.is_null() => None,
        Some(value) => Some(convert(value)?),
    })
}

// an unsupported non-default name is dropped under drop_params or refused the way UnsupportedParamsError is
pub(super) fn apply_transcription_policy(
    options: &mut Object,
    model: &str,
    supported: &[&str],
    deployment: &ChatDeployment,
    call_drop: Option<bool>,
) -> Result<(), AudioError> {
    // _check_valid_arg reads the call's flag and the global one as an OR
    let drop_params = call_drop == Some(true)
        || deployment.global_drop_params
        || deployment.drop_policy.drop_params == Some(true);
    let mut unsupported = Vec::new();
    for name in TRANSCRIPTION_PARAMS {
        if options
            .get(name)
            .is_none_or(|value| value.is_null() || supported.contains(&name))
        {
            continue;
        }
        if drop_params
            || deployment
                .drop_policy
                .additional_drop_params
                .iter()
                .any(|dropped| dropped.as_str() == name)
        {
            options.remove(name);
            continue;
        }
        unsupported.push(name.to_owned());
    }
    if unsupported.is_empty() {
        return Ok(());
    }
    Err(AudioError::UnsupportedParams {
        model: model.to_owned(),
        names: unsupported,
    })
}
