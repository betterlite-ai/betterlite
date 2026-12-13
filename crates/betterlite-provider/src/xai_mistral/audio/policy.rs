use super::AudioError;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::openai_base_config::Object;

// get_optional_params_transcription validates exactly these names against the provider's list
pub(super) const TRANSCRIPTION_PARAMS: [&str; 5] = [
    "language",
    "prompt",
    "response_format",
    "temperature",
    "timestamp_granularities",
];

// an unsupported non-default name is dropped under drop_params or refused the way UnsupportedParamsError is
pub(super) fn apply_transcription_policy(
    options: &mut Object,
    model: &str,
    supported: &[&str],
    deployment: &ChatDeployment,
) -> Result<(), AudioError> {
    let drop_params =
        deployment.global_drop_params || deployment.drop_policy.drop_params == Some(true);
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
