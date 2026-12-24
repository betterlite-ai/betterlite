use axum::extract::Request;
use axum::http::StatusCode;
use axum::response::Response;
use betterlite_core::api::request_body::{JsonObject, RequestBodyError};
use betterlite_transcribe::operations::transcribe_operations;
use betterlite_transcribe::records::TranscribeRefusal;
use secrecy::ExposeSecret as _;

use crate::pass_through_credentials::PassThroughSecrets;
use crate::pass_through_credentials::error::PassThroughSecretError;
use crate::passthrough_common_routes::helpers::{RouteResult, detail_response};

use super::ports::SpeechBodyError;
use super::{SpeechCaller, SpeechRouteDeps, secret_failure};

mod policy;
mod signing;

pub const TRANSCRIBE_PROVIDER: &str = "transcribe";
pub const TRANSCRIBE_TARGET_PREFIX: &str = "Transcribe";

// _resolve_aws_passthrough_region's names, in LiteLLM's order
const REGION_NAMES: [&str; 3] = ["AWS_REGION_NAME", "AWS_REGION", "AWS_DEFAULT_REGION"];
const MISSING_REGION: &str = "AWS region not found. Set AWS_REGION_NAME in the proxy environment.";
const NOT_AN_OBJECT: &str = "Request body must be a JSON object";
const STREAM_MEMBER: &str = "'stream' is not an Amazon Transcribe request member";
const SDK_TARGET: &str = "Expected an X-Amz-Target header of the form Transcribe.<Operation>";

// one admitted Transcribe call; the request and response stay apart, since a body is not Sync across an await
#[derive(Clone, Copy)]
struct TranscribeCall<'call> {
    operation: &'call str,
    region: &'call str,
    body: &'call JsonObject,
    caller: SpeechCaller<'call>,
}

// transcribe_proxy_route: the operation, the region, the body read, its shape and the stream key, in that order
pub async fn transcribe_route(
    operation: &str,
    mut request: Request,
    response: Response,
    caller: SpeechCaller<'_>,
    deps: &SpeechRouteDeps,
) -> Response {
    let operations = transcribe_operations();
    if !operations.contains(operation) {
        let names: Vec<&str> = operations.into_iter().collect();
        let detail = format!(
            "Unsupported Amazon Transcribe operation: {operation}. Supported operations: {}",
            names.join(", ")
        );
        return detail_response(StatusCode::BAD_REQUEST, &detail);
    }
    let region = match transcribe_region(&deps.credentials.secrets).await {
        Ok(Some(name)) => name,
        Ok(None) => return detail_response(StatusCode::BAD_REQUEST, MISSING_REGION),
        Err(error) => return secret_failure(&error),
    };
    let body = match checked_body(&mut request, deps).await {
        Ok(body) => body,
        Err(failure) => return *failure,
    };
    let call = TranscribeCall {
        operation,
        region: &region,
        body: &body,
        caller,
    };
    let signed_body = match policy::policy_body(call, deps).await {
        Ok(policy_body) => policy_body,
        Err(failure) => return *failure,
    };
    signing::signed_relay(call, signed_body, request, response, deps).await
}

// _resolve_aws_passthrough_region: LiteLLM reads all three names, then keeps the first non-empty one
pub async fn transcribe_region(
    secrets: &PassThroughSecrets,
) -> Result<Option<String>, PassThroughSecretError> {
    let mut region = None;
    for name in REGION_NAMES {
        let value = secrets.secret_str(name).await?;
        if region.is_none() {
            region = value.map(|secret| secret.expose_secret().to_owned());
        }
    }
    Ok(region)
}

// transcribe_sdk_proxy_route: X-Amz-Target split at its first dot into the prefix and the operation
pub async fn transcribe_sdk_route(
    request: Request,
    response: Response,
    caller: SpeechCaller<'_>,
    deps: &SpeechRouteDeps,
) -> Response {
    // Starlette decodes header values as latin-1, so every byte is one character
    let target: String = request
        .headers()
        .get("x-amz-target")
        .map_or_else(String::new, |value| {
            value.as_bytes().iter().copied().map(char::from).collect()
        });
    let operation = match target.split_once('.') {
        Some((TRANSCRIBE_TARGET_PREFIX, name)) if !name.is_empty() => name,
        Some(_) | None => return detail_response(StatusCode::BAD_REQUEST, SDK_TARGET),
    };
    transcribe_route(operation, request, response, caller, deps).await
}

// the JSON read whatever the content type is, its object shape, then the stream key
async fn checked_body(request: &mut Request, deps: &SpeechRouteDeps) -> RouteResult<JsonObject> {
    let body = deps.bodies.json_body(request).await.map_err(|error| {
        Box::new(detail_response(
            StatusCode::BAD_REQUEST,
            &body_detail(&error),
        ))
    })?;
    // only the key's presence counts, so a false or null stream member is refused just the same
    if body.contains_key("stream") {
        return Err(Box::new(detail_response(
            StatusCode::BAD_REQUEST,
            STREAM_MEMBER,
        )));
    }
    Ok(body)
}

fn body_detail(error: &SpeechBodyError) -> String {
    match error {
        SpeechBodyError::Json(RequestBodyError::NotAnObject) => NOT_AN_OBJECT.to_owned(),
        SpeechBodyError::Json(_) | SpeechBodyError::Unreadable(_) => {
            format!("Request body must be valid JSON: {error}")
        }
    }
}

// every refusal is an HTTPException with B3644's status and plain detail
fn refusal_response(refusal: &TranscribeRefusal) -> Response {
    let status =
        StatusCode::from_u16(refusal.status_code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    detail_response(status, &refusal.detail)
}
