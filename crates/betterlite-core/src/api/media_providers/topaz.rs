use std::fmt::Display;
use std::time::{Duration, Instant};

use betterlite_http::proxy::UpstreamResponse;
use betterlite_http::proxy::multipart::MultipartPart;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_models::decisions::Json;
use betterlite_models::utf8_text::decode_replacing_invalid;
use betterlite_openai::api::image_contracts::records::ImageHeaders;
use betterlite_openai::image_variations::transport::ImageVariationTransport;
use http::header::{HeaderMap, HeaderName, HeaderValue};
use http::{Method, StatusCode};
use url::Url;
use uuid::Uuid;

use crate::api::image_variations::call::PendingVariation;
use crate::api::image_variations::error::{ImageVariationError, TopazVariationError};
use crate::api::image_variations::topaz::{TopazVariationExecutor, TopazVariationRequest};
use crate::api::topaz::params::get_complete_url;
use crate::api::topaz::reply::{TopazTiming, transform_response};
use crate::api::topaz::upload::{TopazFile, TopazFormFields, transform_request};
use crate::api::topaz::validate_environment;

mod tests;

// aiohttp's default ClientSession timeout, since the async handler gives its post no timeout of its own
const SESSION_TIMEOUT: Duration = Duration::from_secs(300);

// BaseLLMAIOHTTPHandler.image_variations for Topaz: a sync call posts through httpx, an async one through an aiohttp session
pub struct TopazVariations<'client, Transport> {
    pub transport: &'client Transport,
    pub identify: fn() -> Uuid,
    pub clock: fn() -> i64,
}

impl<Transport> TopazVariationExecutor for TopazVariations<'_, Transport>
where
    Transport: ImageVariationTransport,
{
    fn execute(
        &self,
        request: TopazVariationRequest,
    ) -> Result<Option<PendingVariation<'_>>, ImageVariationError> {
        let outbound = outbound_request(&request, (self.identify)())?;
        let (transport, clock) = (self.transport, self.clock);
        let (async_call, timeout_seconds) = (request.async_call, request.timeout_seconds);
        let pending: PendingVariation<'_> = Box::pin(async move {
            let started = Instant::now();
            let sent = transport.create_variation(outbound).await;
            let response =
                sent.map_err(|source| transport_failure(&source, async_call, timeout_seconds))?;
            let image = checked(response, async_call)?;
            // the response_ms either transform computes never reaches the ImageResponse
            let timing = TopazTiming::Elapsed(started.elapsed());
            Ok(transform_response(&image, timing, clock()).response)
        });
        Ok(Some(pending))
    }
}

// get_complete_url, validate_environment's fresh headers and transform_request_image_variation's form, as the handler builds them
fn outbound_request(
    request: &TopazVariationRequest,
    boundary: Uuid,
) -> Result<OutboundRequest, ImageVariationError> {
    let address = get_complete_url(Some(request.api_base.as_str()));
    let url = Url::parse(&address).map_err(|source| failure(&source))?;
    let headers =
        validate_environment(Some(&request.api_key)).map_err(|source| failure(&source))?;
    let deadline = if request.async_call {
        SESSION_TIMEOUT
    } else {
        let seconds = request.timeout_seconds;
        Duration::try_from_secs_f64(seconds)
            .map_err(|_invalid| ImageVariationError::InvalidTimeout { seconds })?
    };
    let form = transform_request(
        TopazFile::from(&request.image),
        request.optional_params.clone(),
    );
    Ok(OutboundRequest {
        method: Method::POST,
        url,
        query: Vec::new(),
        headers: header_map(&headers)?,
        body: RequestBody::Multipart {
            boundary: boundary.simple().to_string(),
            parts: form_parts(form, request.async_call)?,
        },
        deadline,
    })
}

// httpx and aiohttp refuse a header HTTP cannot carry before anything is sent; the key stays out of Debug output
fn header_map(headers: &ImageHeaders) -> Result<HeaderMap, TopazVariationError> {
    let mut map = HeaderMap::new();
    for (name, text) in headers {
        let header = HeaderName::from_bytes(name.as_bytes()).map_err(|source| failure(&source))?;
        let mut value = HeaderValue::from_str(text).map_err(|source| failure(&source))?;
        value.set_sensitive(header == "x-api-key");
        map.insert(header, value);
    }
    Ok(map)
}

// httpx writes the data fields before the files, while aiohttp's FormData keeps the order the handler adds them in: files first
fn form_parts(
    form: TopazFormFields,
    async_call: bool,
) -> Result<Vec<MultipartPart>, TopazVariationError> {
    let mut fields = Vec::new();
    for (name, value) in &form.data {
        let text = field_text(value).map_err(|source| failure(&source))?;
        fields.push(MultipartPart {
            name: name.clone(),
            file_name: None,
            content_type: None,
            data: text.into_bytes(),
        });
    }
    let mut files = Vec::new();
    for (name, file) in form.files {
        // only a FileTypes shape prepare_file_tuple cannot read leaves the content null, and both clients refuse it
        let data = file
            .content
            .ok_or_else(|| failure(&"the image upload has no content"))?;
        files.push(MultipartPart {
            name,
            file_name: Some(file.filename),
            content_type: Some(file.content_type),
            data,
        });
    }
    if async_call {
        files.append(&mut fields);
        return Ok(files);
    }
    fields.append(&mut files);
    Ok(fields)
}

// httpx's primitive_value_to_str for a scalar; a list or an object goes as its JSON text
fn field_text(value: &Json) -> Result<String, serde_json::Error> {
    match value {
        Json::Text(text) => Ok(text.clone()),
        Json::Bool(flag) => Ok(flag.to_string()),
        Json::Null => Ok(String::new()),
        Json::Number(_) | Json::List(_) | Json::Object(_) => serde_json::to_string(value),
    }
}

// httpx raises for any status outside 2xx and keeps the body text; aiohttp raises from 400 with the reason phrase alone, which _handle_error answers as a 500
fn checked(response: UpstreamResponse, async_call: bool) -> Result<Vec<u8>, TopazVariationError> {
    let status = response.status;
    match (async_call, status) {
        (true, 0..=399) | (false, 200..=299) => Ok(response.body),
        (true, 400..=u16::MAX) => {
            let reason = StatusCode::from_u16(status)
                .ok()
                .and_then(|code| code.canonical_reason());
            Err(TopazVariationError {
                status_code: Some(500),
                message: reason.unwrap_or_default().to_owned(),
            })
        }
        (false, 0..=199 | 300..=u16::MAX) => Err(TopazVariationError {
            status_code: Some(status),
            message: decode_replacing_invalid(&response.body),
        }),
    }
}

// the sync post raises litellm.Timeout, a 408 naming the timeout it was given; any other failure is _handle_error's 500 with its text
fn transport_failure(
    error: &TransportError,
    async_call: bool,
    timeout_seconds: f64,
) -> TopazVariationError {
    let timed_out = matches!(
        error,
        TransportError::Deadline(_) | TransportError::ConnectTimeout(_)
    );
    if timed_out && !async_call {
        return TopazVariationError {
            status_code: Some(408),
            message: format!(
                "litellm.Timeout: Connection timed out after {timeout_seconds:?} seconds."
            ),
        };
    }
    failure(error)
}

// _handle_error answers a failure that carries no status of its own as a 500 with its text
fn failure(source: &dyn Display) -> TopazVariationError {
    TopazVariationError {
        status_code: Some(500),
        message: source.to_string(),
    }
}
