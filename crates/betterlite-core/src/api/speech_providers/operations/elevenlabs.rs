use std::collections::BTreeMap;

use betterlite_config::sections::speech_call::Settings;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use http::HeaderMap;

use super::super::live_reads::{AudioProvider, CallValues, provider_answers};
use super::super::settings::SpeechProviderSettings;
use super::transport;
use crate::api::elevenlabs::speech::auth::{self, SpeechKeys};
use crate::api::elevenlabs::speech::endpoint;
use crate::api::elevenlabs::speech::error::SpeechError;
use crate::api::elevenlabs::speech::mapping::QUERY_PARAMS_KEY;
use crate::api::elevenlabs::speech::request::transform_request;
use crate::api::speech_call::error::SpeechCallError;
use crate::api::speech_call::operations::SpeechOperation;

// validate_environment reads the key before get_complete_url reads the base, each only past an unset call value
pub(super) async fn answers(
    operation: &SpeechOperation<'_>,
    settings: &Settings,
    secrets: &LiveSecrets,
) -> Result<BTreeMap<String, String>, SpeechCallError> {
    let explicit = transport::explicit_key(operation);
    let call = CallValues {
        api_key: explicit.as_ref(),
        api_base: operation.api_base.as_deref(),
        settings_keys: [settings.api_key.as_ref(), settings.openai_key.as_ref()],
        explicit_region: false,
    };
    provider_answers(AudioProvider::ElevenLabsSpeech, &call, secrets)
        .await
        .map_err(|source| SpeechCallError::Internal {
            message: source.to_string(),
        })
}

pub(super) fn request(
    operation: &SpeechOperation<'_>,
    settings: &Settings,
    answers: &BTreeMap<String, String>,
) -> Result<OutboundRequest, SpeechCallError> {
    let providers = SpeechProviderSettings::load(answers);
    let mut headers = authenticated_headers(operation, settings, &providers)?;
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
    settings: &Settings,
    providers: &SpeechProviderSettings,
) -> Result<HeaderMap, SpeechCallError> {
    let extra = transport::extra_headers(operation)?;
    let explicit = transport::explicit_key(operation);
    let keys = SpeechKeys {
        explicit: explicit.as_ref(),
        global_api_key: settings.api_key.as_ref(),
        global_openai_key: settings.openai_key.as_ref(),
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
