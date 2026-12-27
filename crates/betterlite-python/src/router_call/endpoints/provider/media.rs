use super::{
    Answer, Calls, GenericError, GenericOutcome, Json, SessionState, Target, collect, convert,
    error::{provider_status, status},
    fields::{opt_text, reject_remaining},
};
use crate::embeddings::error::CallFailure;
use crate::embeddings::session::header_map;
use crate::images::session::SilentImageLogger;
use async_trait::async_trait;
use betterlite_core::operation::image_generation::{
    ImageGenerationCall, ImageGenerationResult, ImageRouteFailure,
};
use betterlite_core::operation::moderation::route_error;
use betterlite_http::proxy::{
    JsonPost, ProxiedClient, UpstreamResponse, outbound::OutboundRequest,
    transport_error::TransportError,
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
use betterlite_openai::moderation_request::{ModerationRequest, ModerationRequestError};
use betterlite_openai::moderation_response::ModerationResponse;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use http::HeaderMap;
use serde_json::Number;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;
use tokio::time::sleep;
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
    for key in ignored.split_whitespace() {
        args.shift_remove(key);
    }
    reject_remaining(&args)?;
    let request = convert(&fields)?;
    let response = if model == Json::Null {
        model_free(&state.client, &deployment, &request).await
    } else {
        moderation_execution::send(&state.executor, &deployment, &request)
            .await
            .map(|outcome| outcome.response)
    }
    .map_err(|error| moderation_failure(error, &deployment.litellm_model, state))?;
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

// The shared moderation executor always writes its deployment model. A model-free
// call needs the same credentials and retry policy but only the caller's input.
async fn model_free(
    client: &ProxiedClient,
    deployment: &ChatDeployment,
    request: &ModerationRequest,
) -> Result<ModerationResponse, ModerationError> {
    let url = deployment
        .endpoint_for("moderations")
        .map_err(|source| ModerationError::Endpoint { source })?;
    let authorization = deployment
        .credential()
        .ok_or(ModerationError::MissingApiKey)?;
    let body =
        serde_json::to_vec(request).map_err(|source| ModerationRequestError::Encode { source })?;
    let mut delays = [Duration::from_millis(500), Duration::from_secs(1)].into_iter();
    loop {
        let post = JsonPost {
            url: url.clone(),
            authorization: authorization.clone(),
            headers: Vec::new(),
            body: body.clone(),
            timeout: deployment.timeout,
            body_limit: 0x0200_0000,
        };
        let response = client
            .post_json(post)
            .await
            .map_err(|source| ModerationError::Http { source })?;
        if response.status < 400 {
            return Ok(ModerationResponse::parse(&response.body)?);
        }
        if matches!(response.status, 408 | 409 | 429 | 500..=599)
            && let Some(delay) = delays.next()
        {
            sleep(delay).await;
        } else {
            return Err(ModerationError::Provider {
                response: Box::new(response),
            });
        }
    }
}
