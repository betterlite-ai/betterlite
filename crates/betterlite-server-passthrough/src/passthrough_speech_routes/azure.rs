use axum::extract::Request;
use axum::http::header::{ACCEPT, CONTENT_TYPE, InvalidHeaderValue};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::Response;
use betterlite_core::api::managed_resource_store::is_proxy_admin;
use betterlite_http::passthrough::{join_base_and_endpoint_path, normalize_path};
use percent_encoding::percent_decode_str;
use secrecy::{ExposeSecret as _, SecretString};
use url::Url;

use crate::pass_through_credentials::error::PassThroughSecretError;
use crate::passthrough_common_routes::helpers::detail_response;
use crate::passthrough_openai_routes::helpers::internal_error;
use crate::passthrough_openai_routes::ports::{RouteCall, RouteParams};

use super::ports::SpeechForward;
use super::{SpeechCaller, SpeechRouteDeps, secret_failure};

// LiteLLM keeps these in constants.py, which no task owns
pub const AZURE_SPEECH_PROVIDER: &str = "azure_speech";
pub const SHORT_AUDIO_PREFIX: &str = "/speech/";
pub const BATCH_PREFIX: &str = "/speechtotext/";
pub const FAST_TRANSCRIPTION_PATH: &str = "/speechtotext/transcriptions:transcribe";
pub const STT_DOMAIN: &str = "stt.speech.microsoft.com";
pub const COGNITIVE_DOMAIN: &str = "api.cognitive.microsoft.com";
// Ocp-Apim-Subscription-Key; a header map holds names in lower case, and HTTP compares them without case
pub const SUBSCRIPTION_KEY_HEADER: &str = "ocp-apim-subscription-key";
pub const AZURE_SPEECH_FAMILIES: [(&str, &str); 2] = [
    (SHORT_AUDIO_PREFIX, STT_DOMAIN),
    (BATCH_PREFIX, COGNITIVE_DOMAIN),
];

const MISSING_KEY: &str =
    "Azure Speech credentials not found. Set AZURE_SPEECH_API_KEY in the proxy environment.";
const HEADER_FAILED: &str = "the Azure Speech subscription key is not a valid header value";
const BODY_FAILED: &str = "the Azure Speech request body could not be read";

// canonical_azure_speech_endpoint_path: httpx's path of the endpoint, normalized the way posixpath.normpath does
#[must_use]
pub fn azure_speech_clean_path(endpoint: &str) -> String {
    let raw = endpoint.split(['?', '#']).next().unwrap_or(endpoint);
    // urllib's unquote replaces a byte sequence that is not UTF-8, and so does this decode
    let decoded = percent_decode_str(raw).decode_utf8_lossy();
    let path: &str = if decoded.is_empty() { "/" } else { &decoded };
    let resolved = normalize_path(&format!("/{}", path.trim_start_matches('/')));
    if path.ends_with('/') && resolved != "/" {
        return format!("{resolved}/");
    }
    resolved
}

// the family whose prefix starts the path, then a non-empty api_base for both families, else the region's host
#[must_use]
pub fn resolve_azure_speech_base_url(
    path: &str,
    api_base: Option<&str>,
    region: Option<&str>,
) -> Option<Url> {
    let (_prefix, domain) = AZURE_SPEECH_FAMILIES
        .into_iter()
        .find(|&(prefix, _domain)| path.starts_with(prefix))?;
    if let Some(base) = api_base.filter(|text| !text.is_empty()) {
        return Url::parse(base).ok();
    }
    let name = region.filter(|text| !text.is_empty())?;
    Url::parse(&format!("https://{name}.{domain}")).ok()
}

// azure_speech_path_manages_shared_resources: every batch path but the per-request priced fast transcription
#[must_use]
// ast-grep-ignore: no-one-line-functions - the task names azure_batch_admin_only as LiteLLM's guard predicate
pub fn azure_batch_admin_only(path: &str) -> bool {
    path.starts_with(BATCH_PREFIX) && path != FAST_TRANSCRIPTION_PATH
}

// azure_speech_proxy_route: the family, the admin guard and the key, in LiteLLM's order, then the forward
pub async fn azure_speech_proxy_route(
    endpoint: &str,
    request: Request,
    response: Response,
    caller: SpeechCaller<'_>,
    deps: &SpeechRouteDeps,
) -> Response {
    let path = azure_speech_clean_path(endpoint);
    let (api_base, region) = match azure_settings(deps).await {
        Ok(settings) => settings,
        Err(error) => return secret_failure(&error),
    };
    let Some(base) = resolve_azure_speech_base_url(&path, api_base.as_deref(), region.as_deref())
    else {
        return detail_response(StatusCode::BAD_REQUEST, &unsupported_detail(&path));
    };
    if azure_batch_admin_only(&path) && !is_proxy_admin(Some(caller.principal)) {
        let detail = batch_detail(request.method().as_str(), &path);
        return detail_response(StatusCode::FORBIDDEN, &detail);
    }
    let key = match deps
        .credentials
        .get_credentials(AZURE_SPEECH_PROVIDER, None)
        .await
    {
        Ok(Some(key)) => key,
        Ok(None) => return detail_response(StatusCode::BAD_REQUEST, MISSING_KEY),
        Err(error) => return secret_failure(&error),
    };
    let call = AzureCall {
        endpoint,
        path: &path,
        base,
        key,
        caller,
    };
    forward(call, request, response, deps).await
}

struct AzureCall<'call> {
    endpoint: &'call str,
    path: &'call str,
    base: Url,
    key: SecretString,
    caller: SpeechCaller<'call>,
}

// both settings are read before the family is known, as LiteLLM's call arguments are
async fn azure_settings(
    deps: &SpeechRouteDeps,
) -> Result<(Option<String>, Option<String>), PassThroughSecretError> {
    let secrets = &deps.credentials.secrets;
    let api_base = secrets.secret_str("AZURE_SPEECH_API_BASE").await?;
    let region = secrets.secret_str("AZURE_SPEECH_REGION").await?;
    Ok((
        api_base.map(|secret| secret.expose_secret().to_owned()),
        region.map(|secret| secret.expose_secret().to_owned()),
    ))
}

fn unsupported_detail(path: &str) -> String {
    format!(
        "Unsupported Azure Speech path: {path}. Supported prefixes are {SHORT_AUDIO_PREFIX} and {BATCH_PREFIX}; set AZURE_SPEECH_REGION or AZURE_SPEECH_API_BASE in the proxy environment."
    )
}

fn batch_detail(method: &str, path: &str) -> String {
    format!(
        "{method} {path} manages batch transcription resources that belong to the proxy's Azure Speech subscription and whose cost is unknown at request time, so it is limited to proxy admin keys. Use {FAST_TRANSCRIPTION_PATH} for transcription that is priced per request."
    )
}

// the cleaned path on the base, the two caller headers and the key, and the body byte for byte
async fn forward(
    call: AzureCall<'_>,
    mut request: Request,
    response: Response,
    deps: &SpeechRouteDeps,
) -> Response {
    let mut target = call.base;
    let joined = join_base_and_endpoint_path(target.as_str(), call.path);
    target.set_path(&joined);
    let custom_headers = match upstream_headers(request.headers(), &call.key) {
        Ok(headers) => headers,
        Err(error) => {
            tracing::error!(error = %error, "the Azure Speech key cannot travel in a header");
            return internal_error(HEADER_FAILED);
        }
    };
    let raw_body = match deps.bodies.raw_body(&mut request).await {
        Ok(bytes) => bytes,
        Err(error) => {
            tracing::error!(error = %error, "the Azure Speech request body could not be read");
            return internal_error(BODY_FAILED);
        }
    };
    let params = RouteParams {
        endpoint: call.endpoint.to_owned(),
        target: target.to_string(),
        custom_headers,
        is_streaming_request: false,
        custom_llm_provider: Some(AZURE_SPEECH_PROVIDER.to_owned()),
    };
    let forwarded = SpeechForward {
        params,
        custom_body: None,
        raw_body,
    };
    let relay_call = RouteCall {
        request: &mut request,
        response,
        key: call.caller.key,
    };
    deps.relay.relay(forwarded, relay_call).await
}

// the caller's Authorization is the LiteLLM key, so only content-type and accept go upstream with the proxy's key
fn upstream_headers(
    caller: &HeaderMap,
    key: &SecretString,
) -> Result<HeaderMap, InvalidHeaderValue> {
    let mut headers = HeaderMap::new();
    for name in [CONTENT_TYPE, ACCEPT] {
        if let Some(value) = caller.get(&name) {
            headers.insert(name, value.clone());
        }
    }
    let mut subscription = HeaderValue::from_str(key.expose_secret())?;
    subscription.set_sensitive(true);
    headers.insert(SUBSCRIPTION_KEY_HEADER, subscription);
    Ok(headers)
}
