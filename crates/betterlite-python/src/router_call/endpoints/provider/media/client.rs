use super::{
    ChatDeployment, Duration, EndpointError, GenericError, HeaderMap, ModerationError,
    ModerationResponse, OutboundRequest, ProxiedClient, ResponseHeaders, SessionState, Timestamp,
    TransportError, UpstreamResponse, argument, moderation_failure, transport,
};
use crate::images::error::context as error_context;
use TransportError::{Body, Connect, ConnectTimeout, Deadline, Request};
use betterlite_config::{proxy::ProxyRoute, sections::openai_credentials};
use betterlite_core::{email_date, retry_after::should_retry};
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::{TimeoutDetails, TimeoutStatus};
use betterlite_http::proxy::limits::{TransportLimits, check_headers};
use betterlite_http::proxy::outbound::RequestBody;
use betterlite_openai::workload_identity::{
    auth::WorkloadIdentityAuth as Auth,
    config::{SdkCapability, WorkloadIdentityEnvironment, resolve_config},
    error::WorkloadIdentityError as IdentityError,
    transport::WorkloadIdentityTransport,
};
use betterlite_sdk::call_wrapper::{error::plain_error, ports::WrapperClock};
use http::{HeaderName, HeaderValue, Method, header::AUTHORIZATION};
use indexmap::IndexMap;
use rand::{RngExt as _, rngs::StdRng};
use secrecy::{ExposeSecret as _, SecretString};
use std::ops::Div as _;
use std::sync::{Arc, Mutex, PoisonError};
use url::Url;

type Checked<T> = Result<T, GenericError>;
type Reply = Result<UpstreamResponse, TransportError>;
const ADMIN: &str = "OPENAI_ADMIN_KEY";
const CUSTOM: &str = "OPENAI_CUSTOM_HEADERS";
const LIMIT: usize = TransportLimits::DEFAULT.header_bytes;

pub(in crate::router_call::endpoints) struct Client<T = ProxiedClient> {
    pub(in crate::router_call::endpoints) state: Arc<SessionState>,
    pub(in crate::router_call::endpoints) clock: Arc<dyn WrapperClock>,
    pub(in crate::router_call::endpoints) transport: Arc<T>,
    pub(in crate::router_call::endpoints) cached: Mutex<Option<Arc<Auth<T>>>>,
}

impl<T: WorkloadIdentityTransport> Client<T> {
    fn identity(&self, deployment: &ChatDeployment) -> Result<Option<Arc<Auth<T>>>, IdentityError> {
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
            let timer = Arc::new(move || clock.monotonic());
            let sender = Arc::clone(&self.transport);
            Arc::new(Auth::new(sdk, sender, timer))
        });
        Ok(Some(Arc::clone(auth)))
    }

    pub(super) async fn send(
        &self,
        deployment: &ChatDeployment,
        url: Url,
        mut headers: HeaderMap,
        body: Vec<u8>,
    ) -> Checked<Reply> {
        let redactor = &self.state.redactor;
        let failure = |error: IdentityError| {
            plain_error(&redactor.redact_internal_details(&error.to_string()))
        };
        let identity = self.identity(deployment).map_err(failure)?;
        let explicit = headers.contains_key(AUTHORIZATION);
        let env = &self.state.environment;
        let admin = env.get(ADMIN).is_some_and(|key| !key.is_empty());
        if deployment.api_key.is_none() && identity.is_none() && !(admin && explicit) {
            let model = &deployment.litellm_model;
            let missing = ModerationError::MissingApiKey;
            return Err(moderation_failure(missing, model, &self.state));
        }
        if let Some(auth) = identity.filter(|_| !explicit) {
            let token = match auth.get_token().await {
                Ok(token) => token,
                Err(IdentityError::Transport(error)) => return Ok(Err(error)),
                Err(error) => return Err(GenericError::from(failure(error))),
            };
            let bearer = SecretString::from(format!("Bearer {}", token.expose_secret()));
            let mut field =
                HeaderValue::from_str(bearer.expose_secret()).map_err(EndpointError::Invalid)?;
            field.set_sensitive(true);
            headers.insert(AUTHORIZATION, field);
        }
        let post = OutboundRequest {
            method: Method::POST,
            url,
            query: Vec::new(),
            headers,
            body: RequestBody::Json(body),
            deadline: deployment.timeout,
        };
        Ok(self.transport.send_buffered(post).await)
    }
}

pub(super) fn finish(
    result: Reply,
    model: &str,
    state: &SessionState,
    mut url: Url,
) -> Checked<ModerationResponse> {
    // ConfiguredBase already removed userinfo. The Python SDK exception needs the request destination.
    url.set_query(None);
    url.set_fragment(None);
    let response = result.map_err(|error| {
        let context = error_context(String::from(url), None, None);
        let class = if matches!(error, Deadline(_) | ConnectTimeout(_)) {
            ErrorClass::Timeout(Box::new(TimeoutDetails {
                context,
                original_status: TimeoutStatus::default(),
            }))
        } else if matches!(error, Connect(_) | Request(_) | Body(_)) {
            ErrorClass::ApiConnection(Box::new(context))
        } else {
            return transport(error);
        };
        GenericError::from(class)
    })?;
    let failure = |error| moderation_failure(error, model, state);
    if (200..300).contains(&response.status) {
        return ModerationResponse::parse(&response.body)
            .map_err(|error| failure(ModerationError::Response(error)));
    }
    Err(failure(ModerationError::Provider {
        response: Box::new(response),
    }))
}

pub(super) fn headers(state: &SessionState, target: &ChatDeployment) -> Checked<HeaderMap> {
    let env = &state.environment;
    let route = state.client.policy.route(&target.endpoint);
    if !matches!(route, None | Some(ProxyRoute::Forward(_))) {
        return Err(argument("proxy", "a supported HTTP proxy URL"));
    }
    let json = "application/json";
    let mut headers = IndexMap::from([("Accept", json), ("Content-Type", json)]);
    let credential = target.credential();
    if let Some(value) = &credential {
        headers.insert("Authorization", value.expose_secret());
    }
    for (name, key) in [
        ("OpenAI-Organization", "OPENAI_ORG_ID"),
        ("OpenAI-Project", "OPENAI_PROJECT_ID"),
    ] {
        if let Some(value) = env.get(key).filter(|text| !text.is_empty()) {
            headers.insert(name, value.as_str());
        }
    }
    if let Some(custom) = env.get(CUSTOM) {
        if custom.len() > LIMIT {
            return Err(argument(CUSTOM, "at most 64 KiB"));
        }
        let entries = custom.lines().filter_map(|line| line.split_once(':'));
        for (index, (name, value)) in entries.enumerate() {
            if index >= 256 {
                return Err(argument(CUSTOM, "at most 256 header fields"));
            }
            // Only exact dictionary keys replace earlier entries before HTTP case folding.
            headers.insert(name.trim(), value.trim());
        }
    }
    if let Some(basic) = &target.authorization {
        headers.retain(|name, _| !name.eq_ignore_ascii_case("Authorization"));
        headers.insert("Authorization", basic.expose_secret());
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
    let transient = matches!(
        result,
        Err(Deadline(_) | ConnectTimeout(_) | Connect(_) | Request(_) | Body(_))
    );
    if result.is_err() && !transient {
        return None;
    }
    let mut random = rng.lock().unwrap_or_else(PoisonError::into_inner);
    Some(backoff.mul_f64(random.random::<f64>().mul_add(-0.25, 1.0)))
}
