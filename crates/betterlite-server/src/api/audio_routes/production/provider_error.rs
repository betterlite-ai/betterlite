use super::super::calls::{AudioFailure, generic_failure};
use super::support::has_slug;
use axum::Json;
use axum::body::{Body, HttpBody as _, to_bytes};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse as _, Response};
use betterlite_core::api::speech_call::error::{SpeechException, SpeechFailure};
use betterlite_core::api::speech_providers::operations::runway::map_failure;
use betterlite_error::envelope::WireField;
use betterlite_redact::secret::Redactor;
use serde::{Deserialize, Serialize};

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

pub(super) fn failure(
    mut exception: SpeechException,
    model: &str,
    redactor: &Redactor,
) -> AudioFailure {
    if let Some(name) = model.strip_prefix("runwayml/")
        && let SpeechFailure::Class { class } = &exception.failure
    {
        exception.failure =
            SpeechFailure::Mapped(map_failure(class, &exception.message, name, redactor));
    }
    let (status, error_type, param) = match &exception.failure {
        SpeechFailure::Mapped(class) => {
            let metadata = class.metadata();
            (metadata.status_code, metadata.error_type, metadata.param)
        }
        // aspeech wraps a provider exception without a status in APIConnectionError.
        SpeechFailure::Class { .. } => (500, WireField::Null, WireField::Null),
    };
    if !has_slug(model, &["minimax", "runwayml"]) {
        return AudioFailure::Other(generic_failure(
            exception.message,
            None,
            None,
            Some(status),
            None,
        ));
    }
    // Classification needs the provider text, but an echoed credential must never reach hooks or callers.
    let mut response = generic_failure(exception.message, None, None, Some(status), None);
    response.message = format!(
        "the speech provider request failed with status {}",
        response.code
    );
    // The shared audio renderer carries an explicit null type as an empty string.
    response.error_type = match error_type {
        WireField::Text(value) => value,
        WireField::Null => String::new(),
        WireField::Missing(_) => String::from("None"),
    };
    response.param = match param {
        WireField::Text(value) => Some(value),
        WireField::Null => None,
        WireField::Missing(_) => Some(String::from("None")),
    };
    AudioFailure::Other(response)
}
