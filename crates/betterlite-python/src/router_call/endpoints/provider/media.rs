use super::{Calls, GenericError, Json, SessionState, convert, error::status, fields::argument};
use crate::embeddings::error::CallFailure;
use crate::embeddings::session::header_map;
use async_trait::async_trait;
use betterlite_context::owned_parameter_names::is_litellm_owned_kwarg;
use betterlite_core::operation::image_generation::{
    ImageGenerationCall, ImageGenerationResult, ImageRouteFailure,
};
use betterlite_core::operation::moderation::{
    ModerationCall, ModerationCallInput, ModerationFailure, ModerationResult, route_error,
};
use betterlite_http::proxy::{
    ProxiedClient, UpstreamResponse, outbound::OutboundRequest, transport_error::TransportError,
};
use betterlite_logging::logging_pre_post::error::PrePostError;
use betterlite_models::call_helpers::headers::{HeaderSource, process_response_headers};
use betterlite_openai::chat::deployment::{ChatDeployment, Provider};
use betterlite_openai::files::error::StatusError;
use betterlite_openai::image_generation::call::ImageGenerationCall as Image;
use betterlite_openai::image_generation::error::ImageGenerationFailure;
use betterlite_openai::image_generation::family::select_image_family;
use betterlite_openai::image_generation::logging::{
    ImageGenerationLogger, PostCallRecord, PreCallRecord,
};
use betterlite_openai::image_generation::request::{
    begin_image_generation, finish_image_generation, send_image_generation,
};
use betterlite_openai::image_generation::transport::ImageGenerationTransport;
use betterlite_openai::moderation_execution::{self, ModerationError};
use betterlite_sdk::call_setup::RequestMap;
use http::HeaderMap;
use std::sync::{Mutex, PoisonError};
pub(super) fn moderation_body(args: RequestMap) -> Result<RequestMap, GenericError> {
    let mut fields = RequestMap::new();
    for (key, value) in args {
        match key.as_str() {
            "input" => {
                fields.insert(key, value);
            }
            "model" | "timeout" | "organization" | "base_url" | "deployment_id" | "api_type" => {}
            name if !matches!(
                name,
                "extra_headers" | "default_headers" | "extra_query" | "headers"
            ) && is_litellm_owned_kwarg(name) => {}
            name => return Err(argument(name, "a supported provider parameter")),
        }
    }
    Ok(fields)
}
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
#[async_trait]
impl ModerationCall for Calls {
    async fn moderate(
        &self,
        call: ModerationCallInput<'_>,
    ) -> Result<ModerationResult, ModerationFailure> {
        let result = moderation_execution::send(&self.0.executor, &call.deployment, call.request)
            .await
            .map_err(|error| {
                let redactor = &self.0.redactor;
                if let ModerationError::Provider { response } = error {
                    let details = StatusError::from_response(response.status, &response.body);
                    return ModerationFailure {
                        status: details.status,
                        error_type: details.error_type,
                        param: details.param,
                        code: details.code,
                        message: redactor.redact_internal_details(&details.message),
                    };
                }
                route_error(&error, redactor)
            })?;
        Ok(ModerationResult {
            response: result.response,
            upstream_time: result.upstream_time,
            upstream_headers: result.upstream.headers,
        })
    }
}
struct Silent;
impl ImageGenerationLogger for Silent {
    fn pre_call(&mut self, _record: PreCallRecord) -> Result<(), PrePostError> {
        Ok(())
    }
    fn post_call(&mut self, _record: PostCallRecord) {}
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
        let prepared =
            begin_image_generation(input, &mut Silent).map_err(|error| image_error(&error))?;
        let transport = ImageTransport {
            client: &self.0.client,
            rejected: Mutex::new(None),
        };
        let sent = send_image_generation(&prepared, &transport).await;
        let result = finish_image_generation(&prepared, sent, &mut Silent)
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
