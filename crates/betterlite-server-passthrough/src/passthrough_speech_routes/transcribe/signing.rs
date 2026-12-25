use axum::extract::Request;
use axum::http::HeaderMap;
use axum::response::Response;
use betterlite_context::aws_partition::get_aws_partition;
use bytes::Bytes;
use indexmap::IndexMap;

use crate::passthrough_common_routes::helpers::RouteResult;
use crate::passthrough_openai_routes::helpers::{header_map, internal_error};
use crate::passthrough_openai_routes::ports::{RouteCall, RouteParams};
use crate::passthrough_speech_routes::SpeechRouteDeps;
use crate::passthrough_speech_routes::ports::SpeechForward;

use super::policy::PolicyBody;
use super::{TRANSCRIBE_PROVIDER, TRANSCRIBE_TARGET_PREFIX, TranscribeCall};

const JSON_CONTENT_TYPE: &str = "application/x-amz-json-1.1";
const SIGNING_FAILED: &str = "the Transcribe request could not be signed";
const HEADERS_FAILED: &str = "the signed Transcribe headers are not valid";

// prepped.url, prepped.headers and prepped.body, the three things the handler receives
struct SignedCall {
    url: String,
    headers: HeaderMap,
    body: Bytes,
}

// the handler gets the signed request as it is: the operation as endpoint, the signed URL, headers and bytes
pub(super) async fn signed_relay(
    call: TranscribeCall<'_>,
    body: PolicyBody,
    mut request: Request,
    response: Response,
    deps: &SpeechRouteDeps,
) -> Response {
    let signed = match signed_call(call.operation, call.region, &body.text, deps).await {
        Ok(signed) => signed,
        Err(failure) => return *failure,
    };
    let params = RouteParams {
        endpoint: call.operation.to_owned(),
        target: signed.url,
        custom_headers: signed.headers,
        is_streaming_request: false,
        custom_llm_provider: Some(TRANSCRIBE_PROVIDER.to_owned()),
    };
    let forwarded = SpeechForward {
        params,
        custom_body: Some(body.custom),
        raw_body: signed.body,
    };
    let relay_call = RouteCall {
        request: &mut request,
        response,
        key: call.caller.key,
    };
    deps.relay.relay(forwarded, relay_call).await
}

// sign_aws_json_post for service transcribe at the regional host with the JSON 1.1 headers
async fn signed_call(
    operation: &str,
    region: &str,
    text: &str,
    deps: &SpeechRouteDeps,
) -> RouteResult<SignedCall> {
    let dns_suffix = get_aws_partition(Some(region)).dns_suffix;
    let target = format!("https://transcribe.{region}.{dns_suffix}/");
    let headers = [
        ("Content-Type".to_owned(), JSON_CONTENT_TYPE.to_owned()),
        (
            "X-Amz-Target".to_owned(),
            format!("{TRANSCRIBE_TARGET_PREFIX}.{operation}"),
        ),
    ];
    let signing = deps.signer.sign_json_post(region, &target, text, &headers);
    let signed = signing.await.map_err(|error| {
        tracing::error!(error = %error, "the Transcribe request could not be signed");
        Box::new(internal_error(SIGNING_FAILED))
    })?;
    let pairs: IndexMap<String, String> = signed.headers.into_iter().collect();
    let signed_headers = header_map(&pairs).map_err(|error| {
        tracing::error!(error = %error, "a signed Transcribe header cannot be sent");
        Box::new(internal_error(HEADERS_FAILED))
    })?;
    Ok(SignedCall {
        url: signed.url,
        headers: signed_headers,
        body: Bytes::from(signed.body),
    })
}
