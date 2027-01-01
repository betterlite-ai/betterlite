use std::collections::BTreeMap;
use std::time::SystemTime;

use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use http::HeaderValue;
use secrecy::ExposeSecret;

use super::super::live_reads::CallValues;
use super::transport;
use crate::api::polly::speech::credentials::CredentialResolver;
use crate::api::polly::speech::error::SpeechError;
use crate::api::polly::speech::region::{
    AWS_REGION, AWS_REGION_NAME, RegionEnvironment, explicit_region,
};
use crate::api::polly::speech::request::{self, Dispatch, Dispatched, SignedRequest};
use crate::api::speech_call::error::SpeechCallError;
use crate::api::speech_call::operations::SpeechOperation;

pub(super) fn call_values(
    operation: &SpeechOperation<'_>,
) -> Result<CallValues<'static>, SpeechCallError> {
    let (kwargs, optional) = request::region_fields(&operation.kwargs, &operation.optional_params)
        .map_err(|source| failure(&source))?;
    Ok(CallValues {
        api_key: None,
        api_base: None,
        settings_keys: [None, None],
        explicit_region: explicit_region(kwargs, optional).is_some(),
    })
}

pub(super) async fn request(
    operation: &SpeechOperation<'_>,
    answers: &BTreeMap<String, String>,
    credentials: Option<&dyn CredentialResolver>,
) -> Result<OutboundRequest, SpeechCallError> {
    let dispatched = dispatch(operation, answers)?;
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

fn dispatch(
    operation: &SpeechOperation<'_>,
    answers: &BTreeMap<String, String>,
) -> Result<Dispatched, SpeechCallError> {
    request::dispatch(Dispatch {
        voice: operation.voice.as_ref(),
        optional_params: operation.optional_params.clone(),
        litellm_params: operation.litellm_params.clone(),
        kwargs: &operation.kwargs,
        api_base: operation.api_base.as_deref(),
        api_key: operation.api_key.as_ref().map(ExposeSecret::expose_secret),
        environment: RegionEnvironment {
            region_name: answers.get(AWS_REGION_NAME).map(String::as_str),
            region: answers.get(AWS_REGION).map(String::as_str),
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
