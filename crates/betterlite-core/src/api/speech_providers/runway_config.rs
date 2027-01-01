use betterlite_http::proxy::transport_error::TransportError;
use betterlite_openai::api::speech_provider_contract::SpeechVoice;
use betterlite_openai::openai_base_config::Object;

use http::{HeaderMap, HeaderValue};

use crate::api::runway::speech::mapping;
use crate::api::runway::tasks::error::RunwayTaskError;
use crate::api::speech_call::operations::{SpeechConfigOperation, SpeechMappingOptions};

// Only mapping runs at config selection. Runway credentials belong to the live call.
pub(super) struct RunwayConfig;

impl SpeechConfigOperation for RunwayConfig {
    fn map_openai_params(
        &self,
        _model: &str,
        _optional_params: Object,
        options: &SpeechMappingOptions,
    ) -> (Option<SpeechVoice>, Object) {
        mapping::map_openai_params(options.voice.as_ref())
    }
}

// The task poll reads the version values as one comma-separated header.
pub(super) fn version_header(
    headers: &mut HeaderMap,
    extra: Option<&Object>,
    default: &str,
) -> Result<(), RunwayTaskError> {
    const VERSION: &str = "X-Runway-Version";
    let Some(fields) = extra else {
        return Ok(());
    };
    let mut values: Vec<&str> = fields
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case(VERSION))
        .filter_map(|(_, value)| value.as_str())
        .collect();
    if values.is_empty() {
        return Ok(());
    }
    if !fields.contains_key(VERSION) {
        values.push(default);
    }
    let merged =
        HeaderValue::try_from(values.join(", ")).map_err(RunwayTaskError::InvalidHeader)?;
    headers.insert("x-runway-version", merged);
    Ok(())
}

pub(super) fn separate_versions(
    headers: &mut HeaderMap,
    versions: &[String],
) -> Result<(), TransportError> {
    const VERSION: &str = "x-runway-version";
    if versions.is_empty() {
        return Ok(());
    }
    let combined = versions.join(", ");
    let merged = headers.remove(VERSION);
    // The part left after the caller's values is the version that validation appended.
    let default = merged
        .as_ref()
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix(&combined))
        .and_then(|tail| tail.strip_prefix(", "));
    for version in versions.iter().map(String::as_str).chain(default) {
        let value =
            HeaderValue::try_from(version).map_err(|source| TransportError::InvalidHeader {
                name: VERSION.to_owned(),
                source,
            })?;
        headers.append(VERSION, value);
    }
    Ok(())
}
