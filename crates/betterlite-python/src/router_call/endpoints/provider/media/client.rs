use super::{
    Calls, ChatDeployment as Route, Duration, Exchange, GenericError, HeaderMap, Identity,
    IdentityError, Invalid, ModerationError, ModerationRequest as Input, ModerationResponse,
    OutboundRequest, ProxiedClient, ResponseHeaders, SdkExchange, SessionState as Session,
    Timestamp, TransportError, UpstreamResponse, argument, authorized, convert, moderation_failure,
    transport,
};
use crate::images::error::context as error_context;
use IdentityError::{TokenUnusable, Transport as Network};
use TransportError::{
    Body, Connect, ConnectTimeout, Deadline, Rejected, Request, TooManyRedirects,
};
use betterlite_config::proxy::ProxyRoute;
use betterlite_core::{email_date, retry_after::should_retry};
use betterlite_error::error::ErrorClass::{ApiConnection, Timeout, Unclassified};
use betterlite_error::error::details::{TimeoutDetails, TimeoutStatus};
use betterlite_http::error::HttpError;
use betterlite_http::proxy::limits::{TransportLimits, check_headers};
use betterlite_http::proxy::multipart::{MultipartPart, encode};
use betterlite_http::proxy::outbound::RequestBody;
use betterlite_models::controls::multipart::{self, DEFAULT_MAX_RECURSE_DEPTH as DEPTH};
use betterlite_openai::workload_identity::transport::WorkloadIdentityTransport;
use http::{
    HeaderName, HeaderValue,
    header::{AUTHORIZATION, CONTENT_TYPE, Entry},
};
use indexmap::IndexMap;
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

impl Exchange for SdkExchange {
    async fn dispatch(
        &self,
        client: &ProxiedClient,
        request: OutboundRequest,
    ) -> Result<UpstreamResponse, TransportError> {
        client.send_exchange(request).await
    }

    fn message(url: Url, _: &IdentityError) -> String {
        // The SDK reconstructs its failed moderation POST from this URL.
        String::from(url)
    }
}

impl<T: WorkloadIdentityTransport> Exchange for T {
    async fn dispatch(
        &self,
        client: &ProxiedClient,
        request: OutboundRequest,
    ) -> Result<UpstreamResponse, TransportError> {
        // A supplied transport must still respect the session's proxy rejections.
        if matches!(
            client.policy.route(&request.url),
            Some(ProxyRoute::Unsupported { .. } | ProxyRoute::Invalid { .. })
        ) {
            return client.send_exchange(request).await;
        }
        self.send_exchange(request).await
    }

    fn message(url: Url, error: &IdentityError) -> String {
        if let Network(Rejected(cause)) = error {
            return cause.to_string();
        }
        String::from(url)
    }
}

fn joined_content_type(head: &HeaderMap) -> Checked<String> {
    let fields = head
        .get_all(CONTENT_TYPE)
        .iter()
        .map(HeaderValue::to_str)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_error| argument(CUSTOM, "ASCII Content-Type values"))?;
    Ok(fields.join(", "))
}

pub(super) fn body(input: &Input, head: &mut HeaderMap, state: &Session) -> Checked<RequestBody> {
    let value = joined_content_type(head)?;
    if !value.starts_with("multipart/form-data") {
        let json = serde_json::to_vec(input).map_err(Invalid)?;
        return Ok(RequestBody::Json(json));
    }
    let parts: Vec<_> = multipart::serialize_multipart_fields(&convert(input)?, DEPTH)
        .map_err(Invalid)?
        .into_iter()
        .map(|field| MultipartPart {
            name: field.name,
            data: field.value.into_bytes(),
            file_name: None,
            content_type: None,
        })
        .collect();
    let generate = || (state.executor.next_id)().simple().to_string();
    // The SDK checks the literal before HTTPX parses parameter names case-insensitively.
    if value.contains("boundary")
        && let Entry::Occupied(fields) = head.entry(CONTENT_TYPE)
    {
        let content_type = fields.get().clone();
        for field in fields {
            field.set_sensitive(false);
        }
        let boundary = value
            .split(';')
            .filter_map(|parameter| parameter.trim_ascii().split_once('='))
            .find(|(key, _)| key.eq_ignore_ascii_case("boundary"))
            .map_or_else(generate, |(_, text)| text.trim_matches('"').to_owned());
        let data = encode(&boundary, &parts).map_err(transport)?;
        return Ok(RequestBody::Bytes { content_type, data });
    }
    head.remove(CONTENT_TYPE);
    Ok(RequestBody::Multipart {
        boundary: generate(),
        parts,
    })
}
pub(super) async fn send_attempt<T>(
    calls: &Calls<T>,
    deployment: &Route,
    outbound: OutboundRequest,
    identity: Option<&Identity>,
) -> Checked<Reply>
where
    T: Exchange,
{
    let state = &calls.0;
    let auth = identity.map(|config| calls.auth(config, None));
    let backup = auth.as_ref().map(|_| outbound.clone());
    let result = authorized(outbound, deployment, auth.as_deref(), state).await?;
    if matches!(&result, Ok(response) if response.status == 401)
        && let (Some(config), Some(rejected), Some(original)) = (identity, auth, backup)
    {
        let refreshed = calls.auth(config, Some(&rejected));
        return authorized(original, deployment, Some(refreshed.as_ref()), state).await;
    }
    Ok(result)
}

const fn connection_failure(error: &IdentityError) -> bool {
    matches!(
        error,
        TokenUnusable
            | Network(
                Connect(_)
                    | Request(_)
                    | Body(_)
                    | TooManyRedirects { .. }
                    | Rejected(
                        HttpError::InvalidProxyUrl { .. }
                            | HttpError::UnsupportedProxyScheme { .. }
                    )
            )
    )
}
pub(super) fn finish<T: Exchange>(
    result: Reply,
    model: &str,
    state: &Session,
    mut url: Url,
) -> Parsed {
    url.set_query(None);
    url.set_fragment(None);
    let response = result.map_err(|error| {
        let context = error_context(T::message(url, &error), None, None);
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
            let message = state.redactor.redact_internal_details(&error.to_string());
            let mut details = error_context(message, None, None);
            if matches!(error, IdentityError::TokenFile { .. }) {
                details.body_type = Some("SubjectTokenProviderError".to_owned());
            }
            Unclassified(Box::new(details))
        };
        GenericError::from(class)
    })?;
    if (200..300).contains(&response.status) {
        ModerationResponse::parse(&response.body).map_err(ModerationError::Response)
    } else {
        Err(ModerationError::Provider {
            response: Box::new(response),
        })
    }
    .map_err(|error| moderation_failure(error, model, state))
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
    let custom = env.get(CUSTOM).map_or("", String::as_str);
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
    if let Err(error) = result
        && !matches!(error, Network(Deadline(_) | ConnectTimeout(_)))
        && !connection_failure(error)
    {
        return None;
    }
    if let Ok(response) = result {
        let headers = ResponseHeaders::from(&response.headers);
        let [hint, millis, standard] =
            ["x-should-retry", "retry-after-ms", "retry-after"].map(|name| headers.get(name));
        let code = response.status;
        let directive = hint.and_then(|text| text.parse().ok());
        if (200..300).contains(&code) || !directive.unwrap_or_else(|| should_retry(code)) {
            return None;
        }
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
    let mut random = rng.lock().unwrap_or_else(PoisonError::into_inner);
    Some(backoff.mul_f64(random.random::<f64>().mul_add(-0.25, 1.0)))
}

mod tests;
