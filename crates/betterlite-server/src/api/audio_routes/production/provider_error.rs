use super::super::calls::{AudioFailure, generic_failure};
use axum::Json;
use axum::body::{Body, HttpBody as _, to_bytes};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse as _, Response};
use betterlite_core::api::speech_call::error::SpeechCallError;
use betterlite_core::api::speech_call_plan::error::AspeechError;
use betterlite_core::api::speech_providers::provider_class;
use betterlite_error::envelope::WireField;
use betterlite_error::error::class_message;
use betterlite_redact::secret::Redactor;
use serde::{Deserialize, Serialize};
use std::fmt::Display;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    error: ProviderError,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ProviderError {
    message: String,
    #[serde(rename = "type")]
    error_type: Option<String>,
    param: (),
    code: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    litellm_call_id: Option<String>,
}

// ProxyException requires a String, so an empty provider type carries null through the shared audio renderer.
pub(crate) async fn nullable_type(response: Response) -> Response {
    if response.status().is_success() {
        return response;
    }
    // The renderer emits a fixed-size JSON body. Leave streams untouched.
    let Some(size) = response
        .body()
        .size_hint()
        .exact()
        .and_then(|len| usize::try_from(len).ok())
    else {
        return response;
    };
    let (mut parts, body) = response.into_parts();
    let Ok(bytes) = to_bytes(body, size).await else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let Ok(mut envelope) = serde_json::from_slice::<Envelope>(&bytes) else {
        return Response::from_parts(parts, Body::from(bytes));
    };
    if envelope.error.error_type.as_deref() != Some("") {
        return Response::from_parts(parts, Body::from(bytes));
    }
    envelope.error.error_type = None;
    parts.headers.remove(header::CONTENT_LENGTH);
    Response::from_parts(parts, Json(envelope).into_response().into_body())
}

pub(crate) fn client_failure<T>(source: T) -> AudioFailure
where
    T: Display,
{
    let message = "could not initialize the speech client";
    tracing::warn!("{message}: {source}");
    AudioFailure::Other(generic_failure(message.to_owned(), None, None, None, None))
}

pub(super) fn provider_failure(
    error: &AspeechError<SpeechCallError>,
    redactor: &Redactor,
) -> AudioFailure {
    let Some(class) = provider_class(error, redactor) else {
        return client_failure(error);
    };
    let metadata = class.metadata();
    let status = metadata.status_code;
    // The proxy needs the provider message to select the status, but it can contain credentials.
    let mut response = generic_failure(class_message(&class), None, None, Some(status), None);
    response.message = format!(
        "the speech provider request failed with status {}",
        response.code
    );
    // The shared audio renderer carries an explicit null type as an empty string.
    response.error_type = match metadata.error_type {
        WireField::Text(value) => value,
        WireField::Null => String::new(),
        WireField::Missing(_) => String::from("None"),
    };
    response.param = match metadata.param {
        WireField::Text(value) => Some(value),
        WireField::Null => None,
        WireField::Missing(_) => Some(String::from("None")),
    };
    AudioFailure::Other(response)
}
