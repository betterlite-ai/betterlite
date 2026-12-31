use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::video_records::VideoObject;
use betterlite_core::api::video_router_calls::calls::VideoRouterError;
use betterlite_core::api::video_selection::{
    error::VideoSelectionError, get_provider_video_config,
};
use betterlite_core::api::video_status_call::error::VideoStatusCallError;
use betterlite_core::api::video_status_call::providers::VideoStatusProviders;
use betterlite_core::api::video_status_call::{VideoStatusCaller, VideoStatusRequest};
use betterlite_core::api::video_status_transport::clients::{
    AsyncClient, ClientFactories, SyncClient, send_pooled,
};
use betterlite_core::api::video_status_transport::config::{
    StatusConfig, VideoErrorClasses, VideoStatusConfig,
};
use betterlite_core::api::video_status_transport::error::{
    BaseLlmException, ProviderFailure, StatusConverter, provider_failure,
};
use betterlite_core::api::video_status_transport::handler::VideoStatusHandler;
use betterlite_core::api::video_status_transport::openai::{error_class, retrieve_object};
use betterlite_core::api::video_status_transport::records::{
    Headers, Params, StatusRequest, VideoEnvironment, VideoReply, VideoRequestContext,
};
use betterlite_http::proxy::pool::PoolError;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_logging::logging_pre_post::env::PrePostEnv;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::videos::VideoOptions;
use betterlite_openai::videos::config::complete_url;
use betterlite_openai::videos::segment::path_url;
use futures_util::FutureExt as _;
use serde::Deserialize;

use super::Calls;
use super::creation::{Creator, Creators};
use super::openai::{OpenAi, eden_error};
use super::queue::{Eden, eden_id};
use super::sdk::{NoBlockingClient, rejected};
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::api::video_generation_call::providers::VideoGenerationProviders;
use betterlite_core::api::videos_http_transport::video_config;
use betterlite_openai::edenai_common::endpoint_url;
use betterlite_openai::edenai_videos;

type StatusResult<T> = Result<T, ProviderFailure>;

// AsyncHTTPHandler over the gateway's pooled client
pub(super) struct PooledStatus(ProxiedClient);

impl SyncClient for NoBlockingClient {
    fn send(&self, _request: &StatusRequest) -> Result<UpstreamResponse, TransportError> {
        Err(TransportError::Closed)
    }
}

#[async_trait]
impl AsyncClient for PooledStatus {
    async fn send(&self, request: &StatusRequest) -> Result<UpstreamResponse, TransportError> {
        send_pooled(&self.0, request).await
    }
}

// The route answers from async handlers only, so the blocking client never sends
impl ClientFactories for OpenAi {
    type Synchronous = NoBlockingClient;
    type Asynchronous = PooledStatus;

    fn sync_client(&self, _ssl_verify: Option<bool>) -> Result<NoBlockingClient, PoolError> {
        Ok(NoBlockingClient)
    }

    fn async_client(
        &self,
        _provider: ProviderId,
        _ssl_verify: Option<bool>,
    ) -> Result<PooledStatus, PoolError> {
        Ok(PooledStatus(self.client.clone()))
    }
}

impl VideoStatusProviders for Creators {
    type Factories = OpenAi;

    fn video_config(
        &self,
        provider: ProviderId,
    ) -> Result<Option<&StatusConfig<'_, OpenAi>>, VideoSelectionError> {
        let Some(tag) = get_provider_video_config(None, provider)? else {
            return Ok(None);
        };
        let Some((config, _source)) = VideoGenerationProviders::video_config(self, &tag) else {
            return Ok(None);
        };
        match config {
            Creator::OpenAi(openai) => Ok(Some(openai)),
            Creator::Eden(eden) => Ok(Some(eden)),
            Creator::Queued(queue) => Ok(Some(queue)),
            Creator::Hosted(_) => Ok(None),
        }
    }
}

impl VideoErrorClasses for OpenAi {
    fn get_error_class(
        &self,
        error_message: &str,
        status_code: u16,
        headers: &Headers,
    ) -> BaseLlmException {
        error_class(error_message, status_code, headers)
    }
}

#[async_trait]
impl VideoStatusConfig for OpenAi {
    type SyncClient = NoBlockingClient;
    type AsyncClient = PooledStatus;

    fn validate_environment(
        &self,
        request: VideoEnvironment<'_>,
    ) -> Result<Headers, ProviderFailure> {
        Ok(self.headers(request.api_key, request.litellm_params))
    }

    fn get_complete_url(
        &self,
        _model: &str,
        api_base: Option<&str>,
        _litellm_params: &Params,
    ) -> Result<String, ProviderFailure> {
        Ok(complete_url(api_base))
    }

    // ast-grep-ignore: no-long-names
    fn transform_video_status_retrieve_request(
        &self,
        video_id: &str,
        context: VideoRequestContext<'_>,
    ) -> Result<(String, Params), ProviderFailure> {
        Ok((
            path_url(video_id, context.api_base, "").map_err(provider_failure)?,
            Params::new(),
        ))
    }

    // ast-grep-ignore: no-long-names
    fn transform_video_status_retrieve_response(
        &self,
        reply: VideoReply<'_>,
        _client: Option<&NoBlockingClient>,
    ) -> Result<VideoObject, ProviderFailure> {
        retrieve_object(&reply)
    }

    // ast-grep-ignore: no-long-names
    async fn async_transform_video_status_retrieve_response(
        &self,
        reply: VideoReply<'_>,
        _client: Option<&PooledStatus>,
    ) -> Result<VideoObject, ProviderFailure> {
        self.transform_video_status_retrieve_response(reply, None)
    }
}

// video_status's declared arguments; an unset timeout is the signature's 600 seconds
#[derive(Deserialize)]
struct Status {
    video_id: String,
    timeout: Option<f64>,
    custom_llm_provider: Option<String>,
    extra_headers: Option<Headers>,
    extra_query: Option<Params>,
    extra_body: Option<Params>,
    #[serde(flatten)]
    kwargs: Params,
}

pub(super) async fn status(
    calls: &Calls,
    fields: VideoOptions,
) -> Result<JsonValue, VideoRouterError> {
    let (input, mut logging) = calls.prepare::<Status>(fields)?;
    let selected = eden_id(input.custom_llm_provider.as_deref(), &input.video_id);
    let eden = calls
        .eden(
            selected,
            &input.kwargs,
            None,
            input.kwargs.get("mock_response"),
        )
        .await?;
    let env = calls.env();
    let (caller, request) = status_call(calls, input, eden, &env)?;
    let lookup = caller.avideo_status(request, None, logging.state()?);
    match lookup.boxed().await {
        Ok(video) => serde_json::to_value(video).map_err(|error| rejected(error.to_string())),
        Err(VideoStatusCallError::Mapped { class, message }) => {
            Err(VideoRouterError::Mapped { class, message })
        }
        Err(error) => Err(rejected(error.to_string())),
    }
}

// B3339's caller over the gateway's OpenAI config, which is also its client factory
fn status_call<'call>(
    calls: &'call Calls,
    input: Status,
    eden: Eden,
    env: &'call PrePostEnv<'call>,
) -> Result<(StatusCaller<'call>, VideoStatusRequest), VideoRouterError> {
    let request = VideoStatusRequest {
        video_id: input.video_id,
        timeout: input
            .timeout
            .map(Duration::try_from_secs_f64)
            .transpose()
            .map_err(|error| rejected(error.to_string()))?,
        custom_llm_provider: input.custom_llm_provider,
        extra_headers: input.extra_headers,
        extra_query: input.extra_query,
        extra_body: input.extra_body,
        kwargs: input.kwargs,
    };
    let factories = &calls.caller.providers;
    let caller = VideoStatusCaller {
        providers: calls.creators(eden, &request.kwargs, None),
        handler: VideoStatusHandler {
            factories,
            logging: env,
            converter: &StatusConverter,
        },
        redactor: calls.caller.redactor.clone(),
        request_timeout: calls.caller.request_timeout,
    };
    Ok((caller, request))
}

type StatusCaller<'call> = VideoStatusCaller<Creators, VideoStatusHandler<'call, OpenAi>>;

impl VideoErrorClasses for Eden {
    fn get_error_class(&self, message: &str, status: u16, headers: &Headers) -> BaseLlmException {
        error_class(message, status, headers)
    }
}

#[async_trait]
impl VideoStatusConfig for Eden {
    type SyncClient = NoBlockingClient;
    type AsyncClient = PooledStatus;

    fn validate_environment(&self, request: VideoEnvironment<'_>) -> StatusResult<Headers> {
        self.headers(video_config::VideoEnvironment {
            model: request.model,
            headers: request.headers,
            api_key: request.api_key,
            litellm_params: request.litellm_params,
        })
        .map_err(eden_error)
    }

    fn get_complete_url(&self, _: &str, base: Option<&str>, _: &Params) -> StatusResult<String> {
        Ok(endpoint_url(base, "videos", &self.env))
    }

    // ast-grep-ignore: no-long-names
    fn transform_video_status_retrieve_request(
        &self,
        id: &str,
        ctx: VideoRequestContext<'_>,
    ) -> Result<(String, Params), ProviderFailure> {
        self.openai.transform_video_status_retrieve_request(id, ctx)
    }

    // ast-grep-ignore: no-long-names
    fn transform_video_status_retrieve_response(
        &self,
        reply: VideoReply<'_>,
        _client: Option<&NoBlockingClient>,
    ) -> Result<VideoObject, ProviderFailure> {
        let video = edenai_videos::status_response(reply.raw_response, reply.custom_llm_provider)
            .map_err(eden_error)?;
        transcode(&video).map_err(provider_failure)
    }

    // ast-grep-ignore: no-long-names
    async fn async_transform_video_status_retrieve_response(
        &self,
        reply: VideoReply<'_>,
        _client: Option<&PooledStatus>,
    ) -> Result<VideoObject, ProviderFailure> {
        self.transform_video_status_retrieve_response(reply, None)
    }
}
