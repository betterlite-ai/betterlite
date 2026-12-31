use std::borrow::Borrow;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_core::dispatch::{Dispatch, error::DispatchError};
use betterlite_core::operation::Operation;
use betterlite_core::operation::image_edit::{
    ImageEditCall as EditPort, ImageEditFiles, ImageEditRequest as DispatchEditRequest,
    ImageEditResult,
};
use betterlite_core::operation::image_generation::ImageRouteFailure;
use betterlite_error::azure_openrouter::openrouter::{
    OpenrouterExceptionInput, map_openrouter_exception,
};
use betterlite_http::proxy::outbound::OutboundRequest;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::call_helpers::headers::{
    AdditionalHeaders, HeaderSource, process_response_headers,
};
use betterlite_models::decisions::Json;
use betterlite_openai::api::image_contracts::records::ImageParams;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::files::stream::flatten_headers;
use betterlite_openai::transcription::transport::TranscriptionTransport;
use betterlite_provider::api::image_contracts::edit::BaseImageEditConfig;
use betterlite_provider::api::image_edit_http::asynchronous::async_image_edit_handler;
use betterlite_provider::api::image_edit_http::error::ImageEditHttpError;
use betterlite_provider::api::image_edit_http::service;
use betterlite_provider::studio_dispatch::{MODEL_PREFIX, media};
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_sdk::router_call_contract::{
    GenericCallExecutor, GenericOutcome, GenericRequest, error::GenericError,
};
use http::HeaderMap;

use super::edit::{Uploads, routed_field};
use super::operations;
use super::success::{ImageMetadata, dispatch_image, now_seconds};
use super::{ImageCalls, Incoming, edit_providers, error};
use crate::api::responses_read_routes::processor::{ProxiedSource, ServerProcessor};
use crate::app::inference::router_calls::router_calls;
use crate::state::ServerState;

// Dispatch returns only the edit body and parsed reply. Each HTTP call keeps its own provider headers.
pub(super) struct EditCall<Calls = Arc<ImageCalls>> {
    pub(super) calls: Calls,
    pub(super) metadata: Mutex<Option<(ChatDeployment, ImageMetadata)>>,
}

impl ImageCalls {
    async fn studio_edit(
        &self,
        input: &media::StudioImageEditInput<'_>,
        headers: HeaderMap,
    ) -> Result<(ImageEditResult, ImageMetadata), ImageRouteFailure> {
        let transport = StudioTransport {
            client: &self.executor.client,
            headers,
            metadata: Mutex::default(),
        };
        let settings = &self.executor.vertex_dispatch_settings;
        let (reply, body) = media::image_answer(&transport, settings, input, input.timeout)
            .await
            .map_err(|failure| error::provider_failure(failure.status, failure.message))?;
        let kept = transport.metadata;
        let metadata = kept.into_inner().unwrap_or_else(PoisonError::into_inner);
        Ok((ImageEditResult { reply, body }, metadata))
    }

    // The SDK adapter returns only the response. OpenRouter also needs the projected headers and typed failures.
    pub(super) async fn edit_http<Config: BaseImageEditConfig>(
        &self,
        config: &Config,
        call: &service::ImageEditCall<'_>,
        state: &mut LoggingState,
    ) -> Result<service::ImageEditOutcome, ImageEditHttpError<Config::Error>> {
        let source = ProxiedSource {
            client: self.executor.client.clone(),
        };
        let deps = service::ImageEditDeps {
            config,
            source: &source,
            supplied: None,
        };
        let env = ServerProcessor::env(&self.executor.redactor);
        let mut log = LogContext { state, env: &env };
        async_image_edit_handler(&deps, call, &mut log).await
    }
}

#[async_trait]
impl EditPort for ImageCalls {
    async fn edit(
        &self,
        deployment: ChatDeployment,
        prompt: Option<&str>,
        files: ImageEditFiles<'_>,
        options: &ImageParams,
    ) -> Result<ImageEditResult, ImageRouteFailure> {
        let call = EditCall {
            calls: self,
            metadata: Mutex::default(),
        };
        call.edit(deployment, prompt, files, options).await
    }
}

#[async_trait]
impl<Calls> EditPort for EditCall<Calls>
where
    Calls: Borrow<ImageCalls> + Send + Sync,
{
    async fn edit(
        &self,
        deployment: ChatDeployment,
        prompt: Option<&str>,
        files: ImageEditFiles<'_>,
        options: &ImageParams,
    ) -> Result<ImageEditResult, ImageRouteFailure> {
        // litellm.aimage_edit takes image as a required argument, so a form without one fails here
        let Some(image) = files.image else {
            return Err(ImageRouteFailure::plain(
                500,
                Some("internal_server_error"),
                "aimage_edit() missing 1 required positional argument: 'image'",
            ));
        };
        let calls = self.calls.borrow();
        let studio = deployment.litellm_model.strip_prefix(MODEL_PREFIX);
        let (result, metadata) = if let Some(model) = studio {
            let (params, headers) = calls.studio_options(options)?;
            let input = media::StudioImageEditInput {
                model,
                prompt,
                images: image.iter().map(|file| file.content.clone()).collect(),
                optional_params: &params,
                api_key: deployment.api_key.as_ref(),
                api_base: (!deployment.api_base.is_empty()).then_some(deployment.api_base.as_str()),
                created: now_seconds(),
                timeout: deployment.timeout,
            };
            calls.studio_edit(&input, headers).await?
        } else {
            edit_providers::edit(calls, &deployment, prompt, files, options).await?
        };
        *self.metadata.lock().unwrap_or_else(PoisonError::into_inner) =
            Some((deployment, metadata));
        Ok(result)
    }
}

// Studio validates its own headers before the transport applies the edit overrides.
struct StudioTransport<'call> {
    client: &'call ProxiedClient,
    headers: HeaderMap,
    metadata: Mutex<ImageMetadata>,
}

impl TranscriptionTransport for StudioTransport<'_> {
    async fn send(&self, mut request: OutboundRequest) -> Result<UpstreamResponse, TransportError> {
        request.headers.extend(self.headers.clone());
        let response = TranscriptionTransport::send(self.client, request).await?;
        let upstream = flatten_headers(&response.headers);
        let mut metadata = self.metadata.lock().unwrap_or_else(PoisonError::into_inner);
        metadata.hidden.additional_headers =
            process_response_headers(HeaderSource::Upstream(&upstream));
        Ok(response)
    }
}

// The router can repeat the provider operation. The uploads and original options survive every attempt.
pub(super) struct EditAttempts {
    pub(super) incoming: Incoming,
    pub(super) files: Uploads,
    pub(super) routed: ImageParams,
    pub(super) passthrough: ImageParams,
    pub(super) dispatch: Arc<Dispatch>,
    pub(super) port: Arc<EditCall>,
}

impl EditAttempts {
    async fn attempt(
        &self,
        deployment: &ChatDeployment,
        mut options: ImageParams,
    ) -> Result<Json, DispatchError> {
        options.extend(self.passthrough.clone());
        self.incoming.apply_defaults(deployment, &mut options, true);
        let files = &self.files;
        let operation = Operation::ImageEdit(DispatchEditRequest {
            call_id: self.incoming.call_id.clone(),
            model_id: deployment.model_id.clone(),
            prompt: operations::text(&mut options, "prompt")?,
            image: (!files.image.is_empty()).then(|| files.image.clone()),
            mask: (!files.mask.is_empty()).then(|| files.mask.clone()),
            options,
            dispatch: Arc::clone(&self.dispatch),
            calls: Arc::<EditCall>::clone(&self.port),
        });
        // The provider body has no authority to set router headers.
        let (body, _untrusted) = dispatch_image(&self.dispatch, operation, "image_edit").await?;
        Ok(body)
    }

    pub(super) async fn execute(
        self: &Arc<Self>,
        deployment: &ChatDeployment,
    ) -> Result<(Json, AdditionalHeaders), DispatchError> {
        let server = self.incoming.parts.extensions.get::<Arc<ServerState>>();
        let Some(active) = server.filter(|state| {
            deployment.litellm_model.starts_with("openrouter/")
                && state.shared.router.get().is_some()
        }) else {
            // A standalone image mount has no router and makes just this one call.
            let body = self.attempt(deployment, self.routed.clone()).await?;
            let headers = [
                "x-litellm-attempted-retries",
                "x-litellm-attempted-fallbacks",
            ]
            .map(|name| (name.to_owned(), Json::Text(String::from("0"))));
            return Ok((body, AdditionalHeaders::from(headers)));
        };
        let calls = router_calls(active)
            .map_err(|source| error::provider_failure(500, source.to_string()))?;
        let mut args = self.routed.clone();
        let group = Json::Text(deployment.model_group.clone());
        args.insert(String::from("model"), group);
        let request = GenericRequest {
            call_type: String::from("aimage_edit"),
            args,
            logging: None,
            caller: Some(Arc::new(self.incoming.auth.clone())),
        };
        let generic = &calls.generic;
        let result = generic.generic_call_with_fallbacks(Arc::<Self>::clone(self), None, request);
        let outcome = Box::pin(result).await.map_err(|source| {
            error::provider_failure(source.class().metadata().status_code, source.to_string())
        })?;
        Self::routed_reply(outcome)
    }

    fn routed_reply(outcome: GenericOutcome) -> Result<(Json, AdditionalHeaders), DispatchError> {
        let GenericOutcome::Json(Json::Object(mut body)) = outcome else {
            return Err(DispatchError::NotBuilt {
                entry: "image_edit",
            });
        };
        let headers = if let Some(Json::Object(mut hidden)) = body.shift_remove("_hidden_params")
            && let Some(Json::Object(values)) = hidden.shift_remove("additional_headers")
        {
            values
        } else {
            AdditionalHeaders::new()
        };
        Ok((Json::Object(body), headers))
    }

    fn selected(&self, args: &ImageParams) -> Option<&ChatDeployment> {
        let Json::Object(info) = args.get("model_info")? else {
            return None;
        };
        let deployments = &self.port.calls.executor.deployments;
        // A deployment using request credentials may carry its configured id as original_model_id.
        ["id", "original_model_id"]
            .into_iter()
            .filter_map(|name| text(info, name))
            .find_map(|id| deployments.iter().find(|row| row.model_id == id))
    }
}

#[async_trait]
impl GenericCallExecutor for EditAttempts {
    async fn call(&self, mut request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        let (model, failure) = if let Some(deployment) = self.selected(&request.args) {
            request.args.retain(|name, _| routed_field(name));
            match self.attempt(deployment, request.args).await {
                Ok(reply) => return Ok(GenericOutcome::Json(reply)),
                Err(source) => (
                    deployment.litellm_model.as_str(),
                    error::dispatch_failure(&source),
                ),
            }
        } else {
            let name = text(&request.args, "model").unwrap_or_default();
            (name, error::unknown_model(name))
        };
        let class = map_openrouter_exception(&OpenrouterExceptionInput {
            model: model.to_owned(),
            custom_llm_provider: String::from("openrouter"),
            error_str: failure.message,
            exception_provider: String::from("OpenrouterException"),
            status_code: Some(failure.status),
            status_code_is_synthesized: false,
        });
        Err(GenericError::from(class))
    }
}
