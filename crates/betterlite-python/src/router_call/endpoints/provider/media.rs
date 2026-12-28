pub(in crate::router_call::endpoints) mod client;
use self::client::{PLACEHOLDER, Reply, moderation_delay};
use super::error::{EndpointError::Invalid, transport};
use super::fields::argument;
use super::{
    Answer, Calls, GenericError, GenericOutcome, Json, SessionState, Target, collect, convert,
    error::{provider_status, status},
    fields::{opt_text, reject_remaining},
};
use super::{Auth, Exchange, Identity, IdentityError, resolve_httpx};
use crate::completion::ports::TokioSleeper;
use crate::embeddings::error::CallFailure;
use crate::embeddings::session::header_map;
use crate::images::session::SilentImageLogger;
use async_trait::async_trait;
use betterlite_config::proxy::ProxyRoute;
use betterlite_core::operation::image_generation::{
    ImageGenerationCall, ImageGenerationResult, ImageRouteFailure,
};
use betterlite_core::operation::moderation::route_error;
use betterlite_http::proxy::{
    ProxiedClient, UpstreamResponse, outbound::OutboundRequest, transport_error::TransportError,
};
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
use betterlite_openai::moderation_request::ModerationRequest;
use betterlite_openai::moderation_response::ModerationResponse;
use betterlite_openai::workload_identity::exchange::TOKEN_EXCHANGE_URL;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use betterlite_sdk::completion_call::ports::Sleeper;
use http::HeaderMap;
use http::{HeaderValue, Method, header::AUTHORIZATION};
use jiff::Timestamp;
use secrecy::ExposeSecret as _;
use serde_json::Number;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;
use url::Url;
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
pub(super) async fn moderate(calls: &Calls, target: Target, mut args: RequestMap) -> Answer {
    let state = &calls.0;
    let deployment = target.resolve(state)?;
    let call_id = opt_text(&mut args, "litellm_call_id")?
        .unwrap_or_else(|| (state.executor.next_id)().to_string());
    let fields = collect(&mut args, "input");
    let model = args.shift_remove("model").unwrap_or(Json::Null);
    let ignored = "timeout request_timeout drop_params organization base_url deployment_id api_type user \
                   extra_headers extra_body default_headers extra_query headers";
    for key in ignored.split_whitespace() {
        args.shift_remove(key);
    }
    reject_remaining(&args)?;
    let request = convert(&fields)?;
    let response = if model == Json::Null {
        let auth = calls.identity(&deployment).map_err(Invalid)?;
        model_free(calls, &deployment, &request, &TokioSleeper, auth.as_ref()).await?
    } else {
        moderation_execution::send(&state.executor, &deployment, &request)
            .await
            .map(|outcome| outcome.response)
            .map_err(|error| moderation_failure(error, &deployment.litellm_model, state))?
    };
    // Moderation has no billable usage.
    let hidden = RequestMap::from([
        ("litellm_model_name".to_owned(), model),
        ("litellm_call_id".to_owned(), Json::Text(call_id)),
        ("response_cost".to_owned(), Json::Number(Number::from(0_u8))),
        (
            "additional_headers".to_owned(),
            Json::Object(RequestMap::new()),
        ),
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
        let prepared = begin_image_generation(input, &mut SilentImageLogger)
            .map_err(|error| image_error(&error))?;
        let transport = ImageTransport {
            client: &self.0.client,
            rejected: Mutex::new(None),
        };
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
fn image_error(error: &ImageGenerationFailure) -> ImageRouteFailure {
    let message = error.to_string();
    let details = StatusError::from_response(error.status().unwrap_or(500), message.as_bytes());
    ImageRouteFailure {
        status: details.status,
        error_type: details.error_type,
        param: details.param,
        code: details.code,
        message,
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
    fn failure(self, error: &ImageGenerationFailure, state: &SessionState) -> ImageRouteFailure {
        let mut rejected = self.rejected.lock().unwrap_or_else(PoisonError::into_inner);
        match rejected.take() {
            Some(details) => ImageRouteFailure {
                status: details.status,
                error_type: details.error_type,
                param: details.param,
                code: details.code,
                message: state.redactor.redact_internal_details(&details.message),
            },
            None => image_error(error),
        }
    }
}

// The shared moderation executor would add a model the caller omitted.
pub(in crate::router_call::endpoints) async fn model_free<T>(
    calls: &Calls<T>,
    deployment: &ChatDeployment,
    request: &ModerationRequest,
    sleeper: &dyn Sleeper,
    identity: Option<&Identity>,
) -> client::Parsed
where
    T: Exchange,
{
    let state = &calls.0;
    let retries = state.default_max_retries;
    let url = deployment
        .endpoint_for("moderations")
        .map_err(|source| Invalid(ModerationError::Endpoint { source }))?;
    let fields = client::headers(state, deployment, identity.is_some())?;
    let workload = identity.filter(|_| fields.get_all(AUTHORIZATION).iter().eq([PLACEHOLDER]));
    let mut backoff = Duration::from_millis(500);
    let mut attempt = 0_i64;
    while attempt <= retries {
        let auth = workload.map(|config| calls.auth(config, None));
        let mut headers = fields.clone();
        headers.insert("x-stainless-retry-count", HeaderValue::from(attempt));
        let outbound = OutboundRequest {
            method: Method::POST,
            url: url.clone(),
            query: Vec::new(),
            body: client::body(request, &mut headers, state)?,
            headers,
            deadline: deployment.timeout,
        };
        let replay = auth.as_ref().map(|_| outbound.clone());
        let mut result = authorized(outbound, deployment, auth.as_deref(), state).await?;
        if matches!(&result, Ok(reply) if reply.status == 401)
            && let (Some(config), Some(rejected), Some(original)) = (workload, auth, replay)
        {
            let refreshed = calls.auth(config, Some(&rejected));
            result = authorized(original, deployment, Some(refreshed.as_ref()), state).await?;
        }
        let now = Timestamp::from_millisecond(calls.1.now().timestamp_millis()).map_err(Invalid)?;
        if attempt < retries
            && let Some(delay) = moderation_delay(&result, backoff, now, &state.executor.random)
        {
            attempt = attempt.saturating_add(1);
            sleeper.sleep(delay).await;
            backoff = backoff.saturating_mul(2).min(Duration::from_secs(8));
            continue;
        }
        return client::finish(result, &deployment.litellm_model, state, url);
    }
    Err(argument("DEFAULT_MAX_RETRIES", "a nonnegative integer"))
}
async fn authorized<T>(
    mut request: OutboundRequest,
    deployment: &ChatDeployment,
    auth: Option<&Auth<T>>,
    state: &SessionState,
) -> Result<Reply, GenericError>
where
    T: Exchange,
{
    if let Some(identity) = auth {
        let exchange = Url::parse(TOKEN_EXCHANGE_URL).map_err(Invalid)?;
        let policy = resolve_httpx(&state.environment);
        if !matches!(policy.route(&exchange), None | Some(ProxyRoute::Forward(_))) {
            return Err(argument("proxy", "a supported HTTP proxy URL"));
        }
        let token = match identity.get_token().await {
            Ok(token) => token,
            Err(error) => return Ok(Err(error)),
        };
        let value = format!("Bearer {}", token.expose_secret());
        let bearer = HeaderValue::try_from(value).map_err(Invalid)?;
        request.headers.insert(AUTHORIZATION, bearer);
    }
    if let Some(value) = &deployment.authorization {
        let field = HeaderValue::from_str(value.expose_secret()).map_err(Invalid)?;
        request.headers.insert(AUTHORIZATION, field);
    }
    let response = request.send_with_redirect_cookies(&state.executor.client, 0x0200_0000);
    Ok(response.await.map_err(IdentityError::Transport))
}
