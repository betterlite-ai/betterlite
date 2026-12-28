use super::super::error::EndpointError;
use super::super::fields::{argument, http_headers};
use super::{
    ChatDeployment, GenericError, HeaderMap, ModerationError, ResponseHeaders, SessionState,
    UpstreamResponse, moderation_failure, status,
};
use betterlite_config::sections::{
    Section as _, azure_endpoints, openai_credentials, openai_workload_identity,
};
use betterlite_core::{email_date, retry_after::should_retry};
use betterlite_http::{
    error::HttpError,
    proxy::{JsonPost, limits::TransportLimits},
};
use betterlite_openai::moderation_request::ModerationRequest;
use betterlite_openai::moderation_response::ModerationResponse;
use betterlite_openai::workload_identity::{
    cache::WorkloadIdentityCredentials,
    config::{SdkCapability, WorkloadIdentityEnvironment, resolve_config},
    error::WorkloadIdentityError,
    transport::WorkloadIdentityTransport,
};
use betterlite_sdk::call_wrapper::{error::plain_error, ports::WrapperClock};
use betterlite_sdk::completion_call::ports::Sleeper;
use http::HeaderValue;
use jiff::Timestamp;
use rand::{RngExt as _, rngs::StdRng};
use secrecy::{ExposeSecret as _, SecretString};
use std::collections::BTreeMap;
use std::ops::Div as _;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

const CUSTOM: &str = "OPENAI_CUSTOM_HEADERS";
const BODY_LIMIT: usize = 0x0200_0000;

pub(in crate::router_call::endpoints) struct Client<T> {
    state: Arc<SessionState>,
    clock: Arc<dyn WrapperClock>,
    credentials: WorkloadIdentityCredentials<T>,
}

impl<T: WorkloadIdentityTransport> Client<T> {
    pub(in crate::router_call::endpoints) fn new(
        state: Arc<SessionState>,
        clock: Arc<dyn WrapperClock>,
        transport: Arc<T>,
    ) -> Self {
        let timer = Arc::clone(&clock);
        let credentials = WorkloadIdentityCredentials::new(
            transport,
            Arc::new(move || timer.monotonic()),
            SdkCapability::AVAILABLE,
        );
        Self {
            state,
            clock,
            credentials,
        }
    }

    pub(in crate::router_call::endpoints) async fn authorization(
        &self,
        deployment: &ChatDeployment,
    ) -> Result<SecretString, GenericError> {
        let identity = openai_workload_identity::Raw::default()
            .convert(&self.state.environment)
            .map_err(EndpointError::Invalid)?;
        let environment = WorkloadIdentityEnvironment {
            env_api_key: self.state.defaults.api_keys.first(),
            litellm_api_base: None,
            credentials: &openai_credentials::Settings::default(),
            identity: &identity,
        };
        let redactor = &self.state.redactor;
        let failure = |error: WorkloadIdentityError| {
            plain_error(&redactor.redact_internal_details(&error.to_string()))
        };
        let base = Some(deployment.endpoint.as_str());
        let Some(config) =
            resolve_config(deployment.api_key.as_ref(), base, environment).map_err(failure)?
        else {
            let model = &deployment.litellm_model;
            return deployment.credential().ok_or_else(|| {
                moderation_failure(ModerationError::MissingApiKey, model, &self.state)
            });
        };
        let auth = self
            .credentials
            .workload_identity_auth(&config)
            .map_err(failure)?;
        let token = auth.get_token().await.map_err(failure)?;
        let value = token.expose_secret();
        Ok(SecretString::from(format!("Bearer {value}")))
    }

    // The shared moderation executor would add a model the caller omitted.
    pub(in crate::router_call::endpoints) async fn send(
        &self,
        deployment: &ChatDeployment,
        request: &ModerationRequest,
        sleeper: &dyn Sleeper,
    ) -> Result<ModerationResponse, GenericError> {
        let env = &self.state.environment;
        let settings = azure_endpoints::Raw::default()
            .convert(env)
            .map_err(EndpointError::Invalid)?;
        let retries = u64::try_from(settings.default_max_retries)
            .map_err(|_| argument("DEFAULT_MAX_RETRIES", "a nonnegative integer"))?;
        let headers = request_headers(env)?;
        let failure = |error| moderation_failure(error, &deployment.litellm_model, &self.state);
        let url = deployment
            .endpoint_for("moderations")
            .map_err(|source| failure(ModerationError::Endpoint { source }))?;
        let body = serde_json::to_vec(request).map_err(EndpointError::Invalid)?;
        let (mut attempt, mut backoff) = (0_u64, Duration::from_millis(500));
        loop {
            let post = JsonPost {
                url: url.clone(),
                authorization: self.authorization(deployment).await?,
                headers: Vec::new(),
                body: body.clone(),
                timeout: deployment.timeout,
                body_limit: BODY_LIMIT,
            };
            let result = self.post(post, &headers, attempt).await;
            let now = Timestamp::try_from(SystemTime::from(self.clock.now()))
                .map_err(EndpointError::Invalid)?;
            if attempt < retries
                && let Some(delay) =
                    moderation_delay(&result, backoff, now, &self.state.executor.random)
            {
                sleeper.sleep(delay).await;
                attempt = attempt.saturating_add(1);
                backoff = backoff.saturating_mul(2).min(Duration::from_secs(8));
                continue;
            }
            return finish(result, &deployment.litellm_model, &self.state);
        }
    }

    async fn post(
        &self,
        post: JsonPost,
        headers: &HeaderMap,
        attempt: u64,
    ) -> Result<UpstreamResponse, HttpError> {
        let client = &self.state.client;
        let mut request = client.json_request(post, "application/json")?;
        request.headers_mut().extend(headers.clone());
        request
            .headers_mut()
            .insert("x-stainless-retry-count", HeaderValue::from(attempt));
        client.execute_buffered(request, BODY_LIMIT).await
    }
}

fn finish(
    result: Result<UpstreamResponse, HttpError>,
    model: &str,
    state: &SessionState,
) -> Result<ModerationResponse, GenericError> {
    if matches!(result, Err(HttpError::Request(_))) {
        return Err(status(None, "Connection error.".to_owned()));
    }
    let failure = |error| moderation_failure(error, model, state);
    let response = result.map_err(|source| failure(ModerationError::Http { source }))?;
    if (200..300).contains(&response.status) {
        return ModerationResponse::parse(&response.body)
            .map_err(|error| failure(ModerationError::Response(error)));
    }
    Err(failure(ModerationError::Provider {
        response: Box::new(response),
    }))
}

fn request_headers(environment: &BTreeMap<String, String>) -> Result<HeaderMap, GenericError> {
    let mut headers = BTreeMap::new();
    for (name, key) in [
        ("openai-organization", "OPENAI_ORG_ID"),
        ("openai-project", "OPENAI_PROJECT_ID"),
    ] {
        if let Some(value) = environment.get(key).filter(|text| !text.is_empty()) {
            headers.insert(name.to_owned(), SecretString::from(value.as_str()));
        }
    }
    if let Some(custom) = environment.get(CUSTOM) {
        if custom.len() > TransportLimits::DEFAULT.header_bytes {
            return Err(argument(CUSTOM, "at most 64 KiB"));
        }
        let entries = custom.lines().filter_map(|line| line.split_once(':'));
        for (index, (name, value)) in entries.enumerate() {
            if index >= 256 {
                return Err(argument(CUSTOM, "at most 256 header fields"));
            }
            // The pinned client applies the last configured value over its defaults.
            headers.insert(
                name.trim().to_ascii_lowercase(),
                SecretString::from(value.trim()),
            );
        }
    }
    http_headers(headers).map_err(|_invalid| argument(CUSTOM, "valid HTTP headers up to 64 KiB"))
}

pub(in crate::router_call::endpoints) fn moderation_delay(
    result: &Result<UpstreamResponse, HttpError>,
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
    if result.is_err() && !matches!(result, Err(HttpError::Timeout | HttpError::Request(_))) {
        return None;
    }
    let mut random = rng.lock().unwrap_or_else(PoisonError::into_inner);
    Some(backoff.mul_f64(random.random::<f64>().mul_add(-0.25, 1.0)))
}
