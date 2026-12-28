use super::{
    Answer, Calls, GenericError, GenericOutcome, Json, Registry, RequestMap, SessionState, Target,
    collect, convert,
    error::{EndpointError, provider_status, status},
    fields::{argument, opt_text, reject_remaining},
};
use crate::embeddings::{error::CallFailure, session::header_map};
use crate::{completion::ports::TokioSleeper, images::session::SilentImageLogger};
use async_trait::async_trait;
use betterlite_config::sections::{Section as _, azure_endpoints};
use betterlite_core::operation::image_generation::{
    ImageGenerationCall, ImageGenerationResult, ImageRouteFailure,
};
use betterlite_core::operation::moderation::route_error;
use betterlite_core::{email_date, retry_after::should_retry};
use betterlite_http::error::HttpError;
use betterlite_http::proxy::{JsonPost, ProxiedClient, UpstreamResponse};
use betterlite_http::proxy::{outbound::OutboundRequest, transport_error::TransportError};
use betterlite_models::call_helpers::headers::{HeaderSource, process_response_headers};
use betterlite_openai::chat::deployment::{ChatDeployment, Provider};
use betterlite_openai::files::error::StatusError;
use betterlite_openai::image_generation::call::ImageGenerationCall as Image;
use betterlite_openai::image_generation::error::ImageGenerationFailure;
use betterlite_openai::image_generation::family::select_image_family;
use betterlite_openai::image_generation::request::{
    begin_image_generation, finish_image_generation, send_image_generation,
};
use betterlite_openai::image_generation::transport::ImageGenerationTransport;
use betterlite_openai::moderation_execution::{self, ModerationError};
use betterlite_openai::moderation_request::{ModerationRequest, ModerationRequestError};
use betterlite_openai::moderation_response::ModerationResponse;
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use betterlite_sdk::completion_call::ports::Sleeper;
use http::HeaderMap;
use jiff::Timestamp;
use rand::{RngExt as _, rngs::StdRng};
use serde_json::Number;
use std::ops::Div as _;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;
pub(super) fn embedding_error(error: CallFailure) -> GenericError {
    match error {
        CallFailure::Class(class) => GenericError::from(*class),
        CallFailure::Invalid(message) => status(Some(400), message),
    }
}
pub(super) fn stamp(body: Json, headers: &HeaderMap) -> Json {
    let entries = header_map(headers).into_iter().collect();
    let additional = process_response_headers(HeaderSource::Upstream(&entries));
    with_headers(body, additional)
}
fn with_headers(mut body: Json, headers: RequestMap) -> Json {
    if let Json::Object(fields) = &mut body {
        let hidden = RequestMap::from([("additional_headers".to_owned(), Json::Object(headers))]);
        fields.insert("_hidden_params".to_owned(), Json::Object(hidden));
    }
    body
}
pub(super) async fn moderate(state: &SessionState, target: Target, mut args: RequestMap) -> Answer {
    let deployment = target.resolve(state)?;
    let call_id = opt_text(&mut args, "litellm_call_id")?
        .unwrap_or_else(|| (state.executor.next_id)().to_string());
    let fields = collect(&mut args, "input");
    let model = args.shift_remove("model").unwrap_or(Json::Null);
    let ignored = "timeout request_timeout drop_params organization base_url deployment_id api_type user \
                   extra_headers extra_body default_headers extra_query headers";
    args.retain(|key, _| !ignored.split_whitespace().any(|name| name == key.as_str()));
    reject_remaining(&args)?;
    let request = convert(&fields)?;
    let result = if model == Json::Null {
        let settings = azure_endpoints::Raw::default()
            .convert(&state.environment)
            .map_err(EndpointError::Invalid)?;
        let retries = u64::try_from(settings.default_max_retries)
            .map_err(|_| argument("DEFAULT_MAX_RETRIES", "a nonnegative integer"))?;
        Registry::model_free(state, &deployment, &request, retries, &TokioSleeper).await
    } else {
        moderation_execution::send(&state.executor, &deployment, &request)
            .await
            .map(|outcome| outcome.response)
    };
    if let Err(ModerationError::Http { source }) = &result
        && model == Json::Null
        && matches!(source, HttpError::Request(_))
    {
        return Err(status(None, "Connection error.".to_owned()));
    }
    let response =
        result.map_err(|err| moderation_failure(err, &deployment.litellm_model, state))?;
    // Moderation has no billable usage.
    let hidden = RequestMap::from([
        ("litellm_model_name".to_owned(), model),
        ("litellm_call_id".to_owned(), Json::Text(call_id)),
        ("response_cost".to_owned(), Json::Number(Number::from(0_u8))),
    ]);
    let mut body: RequestMap = convert(&response)?;
    body.insert("_hidden_params".to_owned(), Json::Object(hidden));
    Ok(GenericOutcome::Json(Json::Object(body)))
}
fn moderation_failure(error: ModerationError, model: &str, state: &SessionState) -> GenericError {
    if let ModerationError::Provider { response } = error {
        let details = StatusError::from_response(response.status, &response.body);
        let headers = ResponseHeaders::from(&response.headers);
        return provider_status(details, model, &state.redactor, Some(headers));
    }
    let failure = route_error(&error, &state.redactor);
    let details = StatusError {
        status: failure.status,
        error_type: failure.error_type,
        param: failure.param,
        code: Some(failure.code.unwrap_or_else(|| failure.status.to_string())),
        message: failure.message,
    };
    provider_status(details, model, &state.redactor, None)
}
#[async_trait]
impl ImageGenerationCall for Calls {
    async fn generate(
        &self,
        deployment: ChatDeployment,
        prompt: &str,
        optional_params: &RequestMap,
    ) -> Result<ImageGenerationResult, ImageRouteFailure> {
        let Provider::OpenAi { model } = deployment.provider else {
            let message = "unsupported image provider";
            return Err(ImageRouteFailure::plain(400, None, message));
        };
        let options = image_options(&model, optional_params);
        let input = Image {
            model,
            prompt: prompt.to_owned(),
            optional_params: options,
            api_key: deployment.api_key,
            api_base: Some(deployment.api_base),
            organization: deployment.organization,
            timeout: deployment.timeout,
            headers: None,
            delegate_async: true,
            now_seconds: self.1.now().timestamp(),
        };
        let transport = ImageTransport {
            client: &self.0.client,
            rejected: Mutex::new(None),
        };
        let prepared = begin_image_generation(input, &mut SilentImageLogger)
            .map_err(|error| transport.failure(&error, &self.0))?;
        let sent = send_image_generation(&prepared, &transport).await;
        let result = finish_image_generation(&prepared, sent, &mut SilentImageLogger)
            .map_err(|error| transport.failure(&error, &self.0))?;
        let body = convert(&result.reply)
            .map_err(|error| ImageRouteFailure::plain(500, None, &error.to_string()))?;
        Ok(ImageGenerationResult {
            body: with_headers(body, result.provider_headers.additional_headers),
            reply: result.reply,
        })
    }
}
fn image_options(model: &str, fields: &RequestMap) -> RequestMap {
    let supported = select_image_family(model).supported_params();
    let mut options = fields.clone();
    options.retain(|key, _| {
        supported.contains(&key.as_str())
            || matches!(key.as_str(), "extra_headers" | "extra_body" | "extra_query")
    });
    options
}
// Keep the provider fields before the image SDK reduces a failed reply to its message.
struct ImageTransport<'call> {
    client: &'call ProxiedClient,
    rejected: Mutex<Option<StatusError>>,
}
impl ImageGenerationTransport for ImageTransport<'_> {
    async fn generate(&self, request: OutboundRequest) -> Result<UpstreamResponse, TransportError> {
        let response = self.client.generate(request).await?;
        if response.status >= 400 {
            let mut rejected = self.rejected.lock().unwrap_or_else(PoisonError::into_inner);
            rejected.get_or_insert(StatusError::from_response(response.status, &response.body));
        }
        Ok(response)
    }
}

impl ImageTransport<'_> {
    fn failure(&self, error: &ImageGenerationFailure, state: &SessionState) -> ImageRouteFailure {
        let mut rejected = self.rejected.lock().unwrap_or_else(PoisonError::into_inner);
        let (details, message) = if let Some(details) = rejected.take() {
            let message = state.redactor.redact_internal_details(&details.message);
            (details, message)
        } else {
            let message = error.to_string();
            let details =
                StatusError::from_response(error.status().unwrap_or(500), message.as_bytes());
            (details, message)
        };
        ImageRouteFailure {
            status: details.status,
            error_type: details.error_type,
            param: details.param,
            code: details.code,
            message,
        }
    }
}

impl Registry {
    // The shared moderation executor would add a model the caller omitted.
    pub(in crate::router_call::endpoints) async fn model_free(
        state: &SessionState,
        deployment: &ChatDeployment,
        request: &ModerationRequest,
        retries: u64,
        sleeper: &dyn Sleeper,
    ) -> Result<ModerationResponse, ModerationError> {
        let url = deployment
            .endpoint_for("moderations")
            .map_err(|source| ModerationError::Endpoint { source })?;
        let authorization = deployment
            .credential()
            .ok_or(ModerationError::MissingApiKey)?;
        let body = serde_json::to_vec(request)
            .map_err(|source| ModerationRequestError::Encode { source })?;
        let (mut attempt, mut backoff) = (0_u64, Duration::from_millis(500));
        let rng = &state.executor.random;
        loop {
            let post = JsonPost {
                url: url.clone(),
                authorization: authorization.clone(),
                headers: Self::moderation_headers(state, attempt),
                body: body.clone(),
                timeout: deployment.timeout,
                body_limit: 0x0200_0000,
            };
            let result = state.client.post_json(post).await;
            if attempt < retries
                && let Some(delay) = Self::moderation_delay(&result, backoff, Timestamp::now(), rng)
            {
                sleeper.sleep(delay).await;
                attempt = attempt.saturating_add(1);
                backoff = backoff.saturating_mul(2).min(Duration::from_secs(8));
                continue;
            }
            let response = result.map_err(|source| ModerationError::Http { source })?;
            if (200..300).contains(&response.status) {
                return Ok(ModerationResponse::parse(&response.body)?);
            }
            let rejected = Box::new(response);
            return Err(ModerationError::Provider { response: rejected });
        }
    }

    fn moderation_headers(state: &SessionState, attempt: u64) -> Vec<(&'static str, String)> {
        let mut headers = vec![("x-stainless-retry-count", attempt.to_string())];
        for (name, key) in [
            ("openai-organization", "OPENAI_ORG_ID"),
            ("openai-project", "OPENAI_PROJECT_ID"),
        ] {
            if let Some(value) = state.environment.get(key).filter(|text| !text.is_empty()) {
                headers.push((name, value.clone()));
            }
        }
        headers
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
}
