use std::time::SystemTime;

use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use http::HeaderValue;
use secrecy::ExposeSecret;

use super::super::live_reads::{AudioProvider, CallValues, provider_answers};
use super::transport;
use crate::api::polly::speech::credentials::CredentialResolver;
use crate::api::polly::speech::error::SpeechError;
use crate::api::polly::speech::region::{REGION_NAME_VARIABLE, REGION_VARIABLE, RegionEnvironment};
use crate::api::polly::speech::request::{self, Dispatch, Dispatched, SignedRequest};
use crate::api::speech_call::error::SpeechCallError;
use crate::api::speech_call::operations::SpeechOperation;

pub(super) async fn request(
    operation: &SpeechOperation<'_>,
    secrets: &LiveSecrets,
    credentials: Option<&dyn CredentialResolver>,
) -> Result<OutboundRequest, SpeechCallError> {
    let dispatched = dispatch(operation, secrets).await?;
    let resolver = credentials.ok_or_else(|| SpeechCallError::Sdk {
        class: "Exception",
        message: String::from("the AWS Polly credentials could not be resolved"),
    })?;
    let signed = request::transform_request(
        &SignedRequest {
            input: &operation.input,
            voice: dispatched.voice.as_deref(),
            optional_params: &dispatched.optional_params,
            litellm_params: &dispatched.litellm_params,
            now: SystemTime::now(),
        },
        resolver,
    )
    .await
    .map_err(|source| failure(&source))?;
    let payload = signed
        .data
        .ssml_body
        .ok_or_else(|| SpeechCallError::Internal {
            message: String::from("the AWS Polly request carries no signed body"),
        })?;
    transport::request(
        operation.timeout_seconds,
        &signed.url,
        transport::header_map(&signed.data.headers.unwrap_or_default())?,
        RequestBody::Bytes {
            content_type: HeaderValue::from_static("application/json"),
            data: payload.into_bytes(),
        },
    )
}

// the region names are read at the call, and only when neither kwargs nor optional_params name a region
async fn dispatch(
    operation: &SpeechOperation<'_>,
    secrets: &LiveSecrets,
) -> Result<Dispatched, SpeechCallError> {
    let explicit_region = request::region_given(&operation.kwargs, &operation.optional_params)
        .map_err(|source| failure(&source))?;
    let call = CallValues {
        api_key: None,
        api_base: None,
        settings_keys: [None, None],
        explicit_region,
    };
    let answers = provider_answers(AudioProvider::AwsPolly, &call, secrets)
        .await
        .map_err(|source| SpeechCallError::Internal {
            message: source.to_string(),
        })?;
    request::dispatch(Dispatch {
        voice: operation.voice.as_ref(),
        optional_params: operation.optional_params.clone(),
        litellm_params: operation.litellm_params.clone(),
        kwargs: &operation.kwargs,
        api_base: operation.api_base.as_deref(),
        api_key: operation.api_key.as_ref().map(ExposeSecret::expose_secret),
        environment: RegionEnvironment {
            region_name: answers.get(REGION_NAME_VARIABLE).map(String::as_str),
            region: answers.get(REGION_VARIABLE).map(String::as_str),
        },
    })
    .map_err(|source| failure(&source))
}

fn failure(error: &SpeechError) -> SpeechCallError {
    let class = match error {
        SpeechError::InvalidRegion { .. } | SpeechError::WrongType { .. } => "ValueError",
        SpeechError::Signing(_) | SpeechError::Credentials { .. } => "Exception",
    };
    SpeechCallError::Sdk {
        class,
        message: error.to_string(),
    }
}
