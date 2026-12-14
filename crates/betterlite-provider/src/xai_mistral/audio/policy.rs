use super::AudioError;
use betterlite_context::non_default_params::names::OPENAI_TRANSCRIPTION_PARAMS;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::openai_base_config::Object;

// transcription()'s own named arguments, its async switch and the proxy's call fields never reach a provider form
const INTERNAL_CALL_FIELDS: [&str; 7] = [
    "atranscription",
    "base_url",
    "drop_params",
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

// LiteLLM validates five names, then reintroduces prompt and temperature as provider extras.
pub(super) fn apply(
    options: &mut Object,
    model: &str,
    supported: &[&str],
    deployment: &ChatDeployment,
    call_drop: Option<bool>,
) -> Result<(), AudioError> {
    let effective = call_drop.or(deployment.drop_policy.drop_params);
    let drop_params = effective.unwrap_or(false) || deployment.global_drop_params;
    let drops = &deployment.drop_policy.additional_drop_params;
    let mut unsupported = Vec::new();
    for name in TRANSCRIPTION_PARAMS {
        if options
            .get(name)
            .is_none_or(|value| value.is_null() || supported.contains(&name))
        {
            continue;
        }
        let listed = drops.iter().any(|key| key == name);
        if listed || (drop_params && OPENAI_TRANSCRIPTION_PARAMS.contains(&name)) {
            options.remove(name);
            continue;
        }
        if !drop_params {
            unsupported.push(name.to_owned());
        }
    }
    if unsupported.is_empty() {
        return Ok(());
    }
    Err(AudioError::UnsupportedParams {
        model: model.to_owned(),
        names: unsupported,
    })
}
