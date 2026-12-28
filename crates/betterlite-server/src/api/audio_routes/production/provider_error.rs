use axum::Json;
use axum::body::{Body, HttpBody as _, to_bytes};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse as _, Response};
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
