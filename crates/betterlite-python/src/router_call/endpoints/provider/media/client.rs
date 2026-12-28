use super::{
    ChatDeployment as Route, Duration, GenericError, HeaderMap, IdentityError, Invalid,
    ModerationError, ModerationRequest as Input, ModerationResponse, ResponseHeaders,
    SessionState as Session, Timestamp, TransportError, UpstreamResponse, argument, convert,
    moderation_failure, transport,
};
use crate::images::error::context as error_context;
use IdentityError::{TokenUnusable, Transport as Network};
use TransportError::{Body, Connect, ConnectTimeout, Deadline, Request, TooManyRedirects};
use betterlite_core::{email_date, retry_after::should_retry};
use betterlite_error::error::ErrorClass::{ApiConnection, Timeout, Unclassified};
use betterlite_error::error::details::{TimeoutDetails, TimeoutStatus};
use betterlite_http::proxy::limits::{TransportLimits, check_headers};
use betterlite_http::proxy::multipart::{MultipartPart, encode};
use betterlite_http::proxy::outbound::RequestBody;
use betterlite_models::controls::multipart::{self, DEFAULT_MAX_RECURSE_DEPTH as DEPTH};
use betterlite_sdk::call_wrapper::error::plain_error;
use http::{HeaderName, HeaderValue, header::AUTHORIZATION};
use indexmap::IndexMap;
use mime_guess::Mime;
use rand::{RngExt as _, rngs::StdRng};
use secrecy::ExposeSecret;
use std::ops::Div as _;
use std::sync::{Mutex, PoisonError};
use url::Url;
pub(super) type Parsed = Checked<ModerationResponse>;
type Checked<T> = Result<T, GenericError>;
pub(super) type Reply = Result<UpstreamResponse, IdentityError>;
pub(super) const PLACEHOLDER: &str = "Bearer workload-identity-auth";
const CUSTOM: &str = "OPENAI_CUSTOM_HEADERS";
const LIMIT: usize = TransportLimits::DEFAULT.header_bytes;
const JSON: &str = "application/json";
const DEFAULTS: [(&str, &str); 2] = [("Accept", JSON), ("Content-Type", JSON)];
pub(super) fn body(input: &Input, headers: &HeaderMap, state: &Session) -> Checked<RequestBody> {
    let kind = headers.get("content-type");
    let Some(header) = kind.filter(|val| val.as_bytes().starts_with(b"multipart/form-data")) else {
        let json = serde_json::to_vec(input).map_err(Invalid)?;
        return Ok(RequestBody::Json(json));
    };
    let mime: Mime = header.to_str().map_err(Invalid)?.parse().map_err(Invalid)?;
    let form_data = convert(input)?;
    let fields = multipart::serialize_multipart_fields(&form_data, DEPTH).map_err(Invalid)?;
    let mut parts = Vec::with_capacity(fields.len());
    for field in fields {
        parts.push(MultipartPart {
            name: field.name,
            data: field.value.into_bytes(),
            file_name: None,
            content_type: None,
        });
    }
    if let Some(boundary) = mime.get_param("boundary") {
        let data = encode(boundary.as_str(), &parts).map_err(transport)?;
        let content_type = header.clone();
        return Ok(RequestBody::Bytes { content_type, data });
    }
    let boundary = (state.executor.next_id)().simple().to_string();
    Ok(RequestBody::Multipart { boundary, parts })
}
fn connection_failure(error: &IdentityError) -> bool {
    matches!(
        error,
        TokenUnusable | Network(Connect(_) | Request(_) | Body(_) | TooManyRedirects { .. })
    )
}
pub(super) fn finish(result: Reply, model: &str, state: &Session, mut url: Url) -> Parsed {
    url.set_query(None);
    url.set_fragment(None);
    let response = result.map_err(|error| {
        let context = error_context(String::from(url), None, None);
        let class = if let Network(Deadline(_) | ConnectTimeout(_)) = error {
            Timeout(Box::new(TimeoutDetails {
                context,
                original_status: TimeoutStatus::default(),
            }))
        } else if connection_failure(&error) {
            ApiConnection(Box::new(context))
        } else if let Network(source) = error {
            return transport(source);
        } else {
            plain_error(&state.redactor.redact_internal_details(&error.to_string()))
        };
        GenericError::from(class)
    })?;
    let result_body = if (200..300).contains(&response.status) {
        ModerationResponse::parse(&response.body).map_err(ModerationError::Response)
    } else {
        let rejected = Box::new(response);
        Err(ModerationError::Provider { response: rejected })
    };
    result_body.map_err(|error| moderation_failure(error, model, state))
}
pub(super) fn headers(state: &Session, target: &Route, workload: bool) -> Checked<HeaderMap> {
    let env = &state.environment;
    let mut headers = IndexMap::from(DEFAULTS);
    let credential = target.api_key.as_ref().and_then(|_| target.credential());
    let auth = credential.as_ref().map(ExposeSecret::expose_secret);
    let bearer = workload.then_some(PLACEHOLDER).or(auth);
    if bearer.is_none() && env.get("OPENAI_ADMIN_KEY").is_none_or(String::is_empty) {
        let missing = ModerationError::MissingApiKey;
        return Err(moderation_failure(missing, &target.litellm_model, state));
    }
    headers.extend(bearer.map(|value| ("Authorization", value)));
    if let Some(custom) = env.get(CUSTOM) {
        if custom.len() > LIMIT {
            return Err(argument(CUSTOM, "at most 64 KiB"));
        }
        let entries = custom.lines().filter_map(|line| line.split_once(':'));
        for (index, (name, value)) in entries.enumerate() {
            if index >= 256 {
                return Err(argument(CUSTOM, "at most 256 header fields"));
            }
            headers.insert(name.trim(), value.trim());
        }
    }
    // The SDK merges custom headers both before and after these defaults, preserving key order.
    for (name, key) in [
        ("OpenAI-Organization", "OPENAI_ORG_ID"),
        ("OpenAI-Project", "OPENAI_PROJECT_ID"),
    ] {
        if let Some(value) = env.get(key).filter(|text| !text.is_empty()) {
            headers.entry(name).or_insert(value.as_str());
        }
    }
    encode_headers(headers)
}
fn encode_headers(headers: IndexMap<&str, &str>) -> Checked<HeaderMap> {
    let invalid = || argument(CUSTOM, "valid HTTP headers up to 64 KiB");
    let mut fields = HeaderMap::new();
    for (name, value) in headers {
        let key = HeaderName::from_bytes(name.as_bytes()).map_err(|_error| invalid())?;
        let mut field = HeaderValue::from_str(value).map_err(|_error| invalid())?;
        field.set_sensitive(!DEFAULTS.contains(&(name, value)));
        fields.try_append(key, field).map_err(|_error| invalid())?;
    }
    if !fields.contains_key(AUTHORIZATION) {
        let mut details = error_context("Missing authentication".to_owned(), None, None);
        details.body_type = Some("TypeError".to_owned());
        return Err(GenericError::from(Unclassified(Box::new(details))));
    }
    check_headers(&fields, LIMIT).map_err(|_error| invalid())?;
    Ok(fields)
}
pub(in crate::router_call::endpoints) fn moderation_delay(
    result: &Reply,
    backoff: Duration,
    now: Timestamp,
    rng: &Mutex<StdRng>,
) -> Option<Duration> {
    if let Ok(response) = result {
        let headers = ResponseHeaders::from(&response.headers);
        let hint = headers.get("x-should-retry");
        let directive = hint.and_then(|text| text.parse::<bool>().ok());
        let code = response.status;
        if (200..300).contains(&code) || !directive.unwrap_or_else(|| should_retry(code)) {
            return None;
        }
        let standard = headers.get("retry-after");
        let millis = headers.get("retry-after-ms");
        let seconds = millis
            .and_then(|text| text.parse::<f64>().ok())
            .map(|value| value.div(1_000.0_f64))
            .or_else(|| standard?.parse().ok())
            .or_else(|| {
                let date = email_date::parsedate_tz(standard?)?;
                let target = Timestamp::from_second(email_date::mktime_tz(&date)?).ok()?;
                Some(target.duration_since(now).as_secs_f64())
            });
        if let Some(delay) = seconds.filter(|value| value.is_finite() && *value > 0.0_f64) {
            let duration = Duration::try_from_secs_f64(delay).ok()?;
            return (delay <= 120.0_f64).then_some(duration);
        }
    }
    if let Err(error) = result
        && !matches!(error, Network(Deadline(_) | ConnectTimeout(_)))
        && !connection_failure(error)
    {
        return None;
    }
    let mut random = rng.lock().unwrap_or_else(PoisonError::into_inner);
    Some(backoff.mul_f64(random.random::<f64>().mul_add(-0.25, 1.0)))
}
