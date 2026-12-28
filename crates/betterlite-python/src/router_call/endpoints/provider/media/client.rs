use super::{
    ChatDeployment as Route, Duration, EndpointError, GenericError, HeaderMap, ModerationError,
    ModerationResponse, ProxiedClient, ResponseHeaders, SessionState, Timestamp, TransportError,
    UpstreamResponse, WorkloadIdentityTransport, argument, moderation_failure, transport,
};
use crate::images::error::context as error_context;
use TransportError::{Body, Connect, ConnectTimeout, Deadline, Request};
use betterlite_config::proxy::{ProxyPolicy, ProxyRoute};
use betterlite_config::sections::openai_credentials;
use betterlite_core::{email_date, retry_after::should_retry};
use betterlite_error::error::ErrorClass::{ApiConnection, Timeout, Unclassified};
use betterlite_error::error::details::{TimeoutDetails, TimeoutStatus};
use betterlite_http::proxy::limits::{TransportLimits, check_headers};
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_openai::workload_identity::{
    auth::WorkloadIdentityAuth as Auth,
    config::{SdkCapability, WorkloadIdentityEnvironment, resolve_config},
    error::WorkloadIdentityError::{self as IdentityError, TokenUnusable, Transport as Network},
    exchange::TOKEN_EXCHANGE_URL,
};
use betterlite_sdk::call_wrapper::{error::plain_error, ports::WrapperClock};
use http::{HeaderName, HeaderValue, Method, header::AUTHORIZATION};
use indexmap::IndexMap;
use rand::{RngExt as _, rngs::StdRng};
use secrecy::{ExposeSecret, SecretString};
use std::ops::Div as _;
use std::sync::{Arc, Mutex, PoisonError};
use url::Url;
type Checked<T> = Result<T, GenericError>;
type Reply<E = IdentityError> = Result<UpstreamResponse, E>;
type Sent<T> = Checked<(Reply, Option<Arc<Auth<T>>>)>;
pub(super) type Parsed = Checked<ModerationResponse>;
const PLACEHOLDER: &str = "Bearer workload-identity-auth";
const CUSTOM: &str = "OPENAI_CUSTOM_HEADERS";
const LIMIT: usize = TransportLimits::DEFAULT.header_bytes;
pub(in crate::router_call::endpoints) struct Client<T = ProxiedClient> {
    pub(in crate::router_call::endpoints) state: Arc<SessionState>,
    pub(in crate::router_call::endpoints) clock: Arc<dyn WrapperClock>,
    pub(in crate::router_call::endpoints) transport: Arc<T>,
    pub(in crate::router_call::endpoints) exchange: Arc<T>,
    pub(in crate::router_call::endpoints) exchange_policy: Arc<ProxyPolicy>,
    pub(in crate::router_call::endpoints) cached: Mutex<Option<Arc<Auth<T>>>>,
}
pub(in crate::router_call::endpoints) trait Transport {
    fn post(&self, request: OutboundRequest) -> impl Future<Output = Reply<TransportError>> + Send;
}
impl Transport for ProxiedClient {
    async fn post(&self, request: OutboundRequest) -> Reply<TransportError> {
        let response = self.send_following(request).await?;
        response.buffered(0x0200_0000).await
    }
}
impl<T: Transport + WorkloadIdentityTransport> Client<T> {
    fn identity(&self, deployment: &Route) -> Result<Option<Arc<Auth<T>>>, IdentityError> {
        let environment = WorkloadIdentityEnvironment {
            env_api_key: self.state.defaults.api_keys.first(),
            litellm_api_base: None,
            credentials: &openai_credentials::Settings::default(),
            identity: &self.state.openai_identity,
        };
        let base = Some(deployment.endpoint.as_str());
        let Some(config) = resolve_config(deployment.api_key.as_ref(), base, environment)? else {
            return Ok(None);
        };
        let sdk = config.to_sdk_workload_identity(SdkCapability::AVAILABLE)?;
        let mut cached = self.cached.lock().unwrap_or_else(PoisonError::into_inner);
        let auth = cached.get_or_insert_with(|| {
            let clock = Arc::clone(&self.clock);
            let sender = Arc::clone(&self.exchange);
            Arc::new(Auth::new(sdk, sender, Arc::new(move || clock.monotonic())))
        });
        Ok(Some(Arc::clone(auth)))
    }
    pub(super) async fn send(&self, to: &Route, url: Url, body: Vec<u8>, retry: u64) -> Sent<T> {
        let redact = &self.state.redactor;
        let failure =
            |err: IdentityError| plain_error(&redact.redact_internal_details(&err.to_string()));
        let identity = self.identity(to).map_err(failure)?;
        let mut fields = headers(&self.state, to, identity.is_some())?;
        fields.insert("x-stainless-retry-count", HeaderValue::from(retry));
        let workload = identity.filter(|_| fields.get_all(AUTHORIZATION).iter().eq([PLACEHOLDER]));
        let bearer = if let Some(auth) = &workload {
            let exchange = Url::parse(TOKEN_EXCHANGE_URL).map_err(EndpointError::Invalid)?;
            check_proxy(self.exchange_policy.route(&exchange))?;
            let token = match auth.get_token().await {
                Ok(token) => token,
                Err(error) => return Ok((Err(error), None)),
            };
            let value = token.expose_secret();
            Some(SecretString::from(format!("Bearer {value}")))
        } else {
            None
        };
        // HTTPX applies URL credentials only after the SDK has authenticated the request.
        if let Some(value) = to.authorization.as_ref().or(bearer.as_ref()) {
            let mut field =
                HeaderValue::from_str(value.expose_secret()).map_err(EndpointError::Invalid)?;
            field.set_sensitive(true);
            fields.insert(AUTHORIZATION, field);
        }
        let post = OutboundRequest {
            method: Method::POST,
            url,
            query: Vec::new(),
            headers: fields,
            body: RequestBody::Json(body),
            deadline: to.timeout,
        };
        let result = self.transport.post(post).await.map_err(Network);
        let rejected = workload.filter(|_| matches!(&result, Ok(reply) if reply.status == 401));
        Ok((result, rejected))
    }
}
pub(super) fn finish(result: Reply, model: &str, state: &SessionState, mut url: Url) -> Parsed {
    url.set_query(None);
    url.set_fragment(None);
    let response = result.map_err(|error| {
        let context = error_context(String::from(url), None, None);
        let class = if let Network(Deadline(_) | ConnectTimeout(_)) = error {
            Timeout(Box::new(TimeoutDetails {
                context,
                original_status: TimeoutStatus::default(),
            }))
        } else if let TokenUnusable | Network(Connect(_) | Request(_) | Body(_)) = error {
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
fn check_proxy(route: Option<&ProxyRoute>) -> Checked<()> {
    matches!(route, None | Some(ProxyRoute::Forward(_)))
        .then_some(())
        .ok_or_else(|| argument("proxy", "a supported HTTP proxy URL"))
}
fn headers(state: &SessionState, target: &Route, workload: bool) -> Checked<HeaderMap> {
    let env = &state.environment;
    check_proxy(state.client.policy.route(&target.endpoint))?;
    let json = "application/json";
    let mut headers = IndexMap::from([("Accept", json), ("Content-Type", json)]);
    let secret = target.api_key.as_ref().map(ExposeSecret::expose_secret);
    let credential = secret.map(|value| SecretString::from(format!("Bearer {value}")));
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
        field.set_sensitive(true);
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
        let seconds = headers
            .get("retry-after-ms")
            .and_then(|text| text.parse::<f64>().ok())
            .map(|milliseconds| milliseconds.div(1_000.0_f64))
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
    if !matches!(
        result,
        Ok(_)
            | Err(TokenUnusable
                | Network(Deadline(_) | ConnectTimeout(_) | Connect(_) | Request(_) | Body(_)))
    ) {
        return None;
    }
    let mut random = rng.lock().unwrap_or_else(PoisonError::into_inner);
    Some(backoff.mul_f64(random.random::<f64>().mul_add(-0.25, 1.0)))
}
