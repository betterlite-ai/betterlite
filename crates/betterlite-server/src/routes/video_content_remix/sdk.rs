use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::vector_store_http_write::service::WriteRequest;
use betterlite_core::api::video_content_call::{
    VideoContentCaller, VideoContentRequest, error::VideoContentCallError,
};
use betterlite_core::api::video_remix_call::{
    RemixRequest, VideoRemixCall, avideo_remix,
    config::DEFAULT_TIMEOUT_SECONDS,
    error::{VideoCallError, VideoCallFailure},
};
use betterlite_core::api::video_remix_list_transport::{
    VideoRemixListTransport,
    client::{VideoClientSource, VideoSyncClient},
    error::VideoRemixListTransportError,
};
use betterlite_core::api::video_router_calls::calls::VideoRouterError;
use betterlite_core::api::video_router_calls::types::VideoCallArgs;
use betterlite_core::api::videos_http_transport::{
    client::{ClientError, ClientRequest, ClientSource},
    video_config::{Headers, Params},
};
use betterlite_core::operation::video_content::Direct;
use betterlite_core::operation::video_generation::Job;
use betterlite_error::error::{ErrorClass, details::ResponseDetails};
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse, transport_error::TransportError};
use betterlite_models::controls::json_value::JsonValue as Metadata;
use betterlite_models::decisions::Json;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::edenai_videos::EdenAiVideoError;
use betterlite_openai::videos::VideoOptions;
use futures_util::FutureExt as _;
use indexmap::IndexMap;
use serde::Deserialize;

use super::Calls;
use super::creation::Creators;
use super::openai::{Failure as TransformError, OpenAi};
use super::provider_headers::ProviderHeadersHandler;
use super::queue::{Eden, eden_id};
use super::status::status;
use super::videos::{generation, list};

impl ClientSource for OpenAi {
    type Client = ProxiedClient;
    fn client(&self, _request: ClientRequest<'_>) -> Result<Self::Client, ClientError> {
        Ok(self.client.clone())
    }
}

pub(super) struct NoBlockingClient;

impl VideoSyncClient for NoBlockingClient {
    fn send(&self, _request: WriteRequest) -> Result<UpstreamResponse, TransportError> {
        Err(TransportError::Closed)
    }
}

impl VideoClientSource for OpenAi {
    type AsyncClient = ProxiedClient;
    type SyncClient = NoBlockingClient;
    type Error = TransformError;

    fn async_client(
        &self,
        _provider: ProviderId,
        _ssl_verify: Option<bool>,
    ) -> Result<ProxiedClient, TransformError> {
        Ok(self.client.clone())
    }
    fn sync_client(&self, _ssl_verify: Option<bool>) -> Result<NoBlockingClient, TransformError> {
        Err(TransformError::Operation)
    }
}

#[derive(Deserialize)]
struct Content {
    video_id: String,
    custom_llm_provider: Option<String>,
    extra_headers: Option<Headers>,
    #[serde(flatten)]
    kwargs: Params,
}

#[derive(Deserialize)]
struct Remix {
    video_id: String,
    prompt: String,
    custom_llm_provider: Option<String>,
    extra_headers: Option<Headers>,
    extra_query: Option<Params>,
    extra_body: Option<Params>,
    mock_response: Option<Json>,
    litellm_metadata: Option<IndexMap<String, Metadata>>,
    litellm_call_id: Option<String>,
    user: Option<String>,
    timeout: Option<f64>,
    #[serde(flatten)]
    extra: Params,
}

impl From<Remix> for VideoRemixCall {
    fn from(input: Remix) -> Self {
        Self {
            video_id: input.video_id,
            prompt: input.prompt,
            custom_llm_provider: input.custom_llm_provider,
            api_key: None,
            api_base: None,
            api_version: None,
            extra_headers: input.extra_headers,
            extra_query: input.extra_query,
            extra_body: input.extra_body,
            mock_response: input.mock_response,
            litellm_metadata: input.litellm_metadata,
            litellm_call_id: input.litellm_call_id,
            user: input.user,
            timeout: Some(input.timeout.unwrap_or(DEFAULT_TIMEOUT_SECONDS)),
            extra: input.extra,
        }
    }
}

pub(super) fn rejected(message: String) -> VideoRouterError {
    VideoRouterError::Mapped {
        class: ErrorClass::BadRequest(Box::new(ResponseDetails::for_provider(
            message.clone(),
            None,
            "openai",
        ))),
        message,
    }
}

pub(super) fn call_failure(failure: VideoCallFailure) -> VideoRouterError {
    if let VideoCallError::Transport(VideoRemixListTransportError::Prepare { source, .. }) =
        &failure.error
        && let Some(TransformError::Eden(EdenAiVideoError::MissingKey(key))) =
            source.source.downcast_ref::<TransformError>()
    {
        return VideoRouterError::Mapped {
            class: key.class(),
            message: key.to_string(),
        };
    }
    VideoRouterError::Mapped {
        class: failure.class,
        message: failure.error.to_string(),
    }
}

fn content_call(
    calls: &Calls,
    input: Content,
    eden: Eden,
) -> (
    VideoContentCaller<Creators, ProviderHeadersHandler>,
    VideoContentRequest,
) {
    let caller = VideoContentCaller {
        providers: calls.creators(eden, &input.kwargs, None),
        handler: ProviderHeadersHandler,
        redactor: calls.caller.redactor.clone(),
        request_timeout: calls.caller.request_timeout,
    };
    let request = VideoContentRequest {
        video_id: input.video_id,
        custom_llm_provider: input.custom_llm_provider,
        extra_headers: input.extra_headers,
        variant: None,
        extra_body: None,
        extra_query: None,
        timeout: None,
        kwargs: input.kwargs,
    };
    (caller, request)
}

#[async_trait]
impl Direct for Calls {
    async fn content(&self, fields: VideoOptions) -> Result<Vec<u8>, VideoRouterError> {
        let (input, mut logging) = self.prepare::<Content>(fields)?;
        let selected = eden_id(input.custom_llm_provider.as_deref(), &input.video_id);
        let eden = self.eden(selected, &input.kwargs, None, None).await?;
        let (caller, request) = content_call(self, input, eden);
        let content = caller.avideo_content(request, None, logging.state()?);
        match content.boxed().await {
            Ok(bytes) => Ok(bytes),
            Err(VideoContentCallError::Mapped { class, message }) => {
                Err(VideoRouterError::Mapped { class, message })
            }
            Err(VideoContentCallError::MappedWithHeaders {
                class,
                message,
                headers,
            }) => Err(VideoRouterError::MappedWithHeaders {
                class,
                message,
                headers,
            }),
            Err(error) => Err(rejected(error.to_string())),
        }
    }

    async fn remix(&self, fields: VideoOptions) -> Result<JsonValue, VideoRouterError> {
        let (input, mut logging) = self.prepare::<Remix>(fields)?;
        let selected = eden_id(input.custom_llm_provider.as_deref(), &input.video_id);
        let eden = self
            .eden(selected, &input.extra, None, input.mock_response.as_ref())
            .await?;
        let transport = VideoRemixListTransport {
            source: self.caller.providers.clone(),
        };
        let env = self.env();
        let answer = avideo_remix(RemixRequest {
            transport: &transport,
            deps: self.deps(&eden, logging.state()?, &env),
            call: &VideoRemixCall::from(input),
            client: None,
        })
        .boxed()
        .await
        .map_err(call_failure)?;
        serde_json::to_value(answer).map_err(|error| rejected(error.to_string()))
    }

    async fn call(&self, job: Job, args: VideoCallArgs) -> Result<JsonValue, VideoRouterError> {
        match job {
            Job::Generation => generation(self, args).await,
            Job::List => list(self, args.fields).await,
            Job::Status => status(self, args.fields).await,
        }
    }
}
