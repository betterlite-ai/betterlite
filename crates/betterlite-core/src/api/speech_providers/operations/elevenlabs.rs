use std::collections::BTreeMap;

use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use http::HeaderMap;
use indexmap::IndexMap;
use secrecy::SecretString;

use super::super::live_reads::CallValues;
use super::super::settings::SpeechProviderSettings;
use super::transport;
use crate::api::elevenlabs::speech::auth::{self, SpeechKeys};
use crate::api::elevenlabs::speech::endpoint;
use crate::api::elevenlabs::speech::error::SpeechError;
use crate::api::elevenlabs::speech::mapping::QUERY_PARAMS_KEY;
use crate::api::elevenlabs::speech::request::transform_request;
use crate::api::speech_call::error::SpeechCallError;
use crate::api::speech_call::operations::SpeechOperation;

pub(super) fn explicit_key(operation: &SpeechOperation<'_>) -> Option<SecretString> {
    operation
        .litellm_params
        .get("api_key")
        .and_then(|value| value.as_str())
        .filter(|text| !text.is_empty())
        .map(SecretString::from)
}

pub(super) fn request(
    operation: &SpeechOperation<'_>,
    call: &CallValues<'_>,
    answers: &BTreeMap<String, String>,
) -> Result<OutboundRequest, SpeechCallError> {
    let providers = SpeechProviderSettings::load(answers);
    let mut headers = authenticated_headers(operation, call, &providers)?;
    let mut optional_params = operation.optional_params.clone();
    let mut litellm_params = operation.litellm_params.clone();
    if let Some(query) = optional_params.remove(QUERY_PARAMS_KEY) {
        litellm_params.insert(QUERY_PARAMS_KEY.to_owned(), query);
    }
    let url = endpoint::complete_url(
        operation.api_base.as_deref(),
        &providers.elevenlabs_api_base,
        &litellm_params,
    )
    .map_err(|source| failure(&source))?;
    let transformed = transform_request(&operation.model, &operation.input, &optional_params);
    if let Some(supplied) = transformed.headers {
        headers.extend(transport::header_map(&supplied)?);
    }
    let body = transformed
        .dict_body
        .ok_or_else(|| SpeechCallError::Internal {
            message: String::from("the ElevenLabs request carries no JSON body"),
        })?;
    let payload = serde_json::to_vec(&body).map_err(|source| SpeechCallError::Internal {
        message: source.to_string(),
    })?;
    transport::request(
        operation.timeout_seconds,
        &url,
        headers,
        RequestBody::Json(payload),
    )
}

fn authenticated_headers(
    operation: &SpeechOperation<'_>,
    call: &CallValues<'_>,
    providers: &SpeechProviderSettings,
) -> Result<HeaderMap, SpeechCallError> {
    let mut extra = IndexMap::new();
    if let Some(fields) = &operation.extra_headers {
        for (name, value) in fields {
            let text = value.as_str().ok_or_else(|| SpeechCallError::Sdk {
                class: "ValueError",
                message: format!("the extra_headers value for {name} must be a string"),
            })?;
            extra.insert(name.clone(), text.to_owned());
        }
    }
    let [global_api_key, global_openai_key] = call.settings_keys;
    let keys = SpeechKeys {
        explicit: call.api_key,
        global_api_key,
        global_openai_key,
        environment: providers.elevenlabs_api_key.as_ref(),
    };
    let validated = auth::validate_environment(&extra, &keys).map_err(|source| failure(&source))?;
    transport::header_map(&validated)
}

fn failure(error: &SpeechError) -> SpeechCallError {
    SpeechCallError::Sdk {
        class: "ValueError",
        message: error.to_string(),
    }
}
