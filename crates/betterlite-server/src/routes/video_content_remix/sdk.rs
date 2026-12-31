use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::vector_store_http_write::service::WriteRequest;
use betterlite_core::api::video_content_call::{
    VideoContentCaller, VideoContentRequest, error::VideoContentCallError,
    handler::ContentTransportHandler,
};
use betterlite_core::api::video_remix_call::{
    RemixRequest, VideoRemixCall, avideo_remix,
    config::DEFAULT_TIMEOUT_SECONDS,
    error::{VideoCallError, VideoCallFailure},
    shared::VideoCallDeps,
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
use betterlite_logging::logging_pre_post::env::{
    DebugSettings, GlobalFlags, PrePostEnv, TracingSink,
};
use betterlite_logging::logging_privacy::request::Decision;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::controls::json_value::JsonValue as Metadata;
use betterlite_models::decisions::Json;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::source::CatalogStore;
use betterlite_openai::edenai_videos::EdenAiVideoError;
use betterlite_openai::videos::VideoOptions;
use chrono::{DateTime, FixedOffset};
use indexmap::IndexMap;
use serde::Deserialize;
use serde::de::DeserializeOwned;

use super::creation::{Creators, HostedVllm};
use super::openai::{Failure as TransformError, OpenAi};
use super::provider_headers::ProviderHeadersHandler;
use super::queue::Eden;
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

pub(super) struct Calls {
    pub(super) caller: Arc<VideoContentCaller<OpenAi, ContentTransportHandler>>,
    pub(super) logging: Mutex<Option<Box<LoggingState>>>,
    pub(super) now: DateTime<FixedOffset>,
    // get_llm_provider's tables, which a create or list call with no provider reads
    pub(super) model_cost: Arc<CatalogStore>,
    pub(super) drop_params: bool,
    // the hosted vLLM create config, which keeps the OpenAI parts it inherits from the content caller
    pub(super) hosted: HostedVllm,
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

impl Calls {
    // Both ports share a single logging state. Only take it once the input has decoded.
    pub(super) fn prepare<Input>(
        &self,
        fields: VideoOptions,
    ) -> Result<(Input, Box<LoggingState>), VideoRouterError>
    where
        Input: DeserializeOwned,
    {
        let input = serde_path_to_error::deserialize(JsonValue::Object(fields))
            .map_err(|error| rejected(error.to_string()))?;
        let logging = self
            .logging
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .ok_or_else(|| rejected("the video request was already dispatched".to_owned()))?;
        Ok((input, logging))
    }

    pub(super) fn env(&self) -> PrePostEnv<'_> {
        PrePostEnv {
            debug: DebugSettings::default(),
            globals: GlobalFlags::default(),
            decision: Decision {
                content: false,
                key_info: false,
            },
            redactor: &self.caller.redactor,
            log: &TracingSink,
            input_callbacks: &[],
            sentry: None,
            logger_fn: None,
            now: self.now,
        }
    }

    fn content_call(
        &self,
        input: Content,
    ) -> (
        VideoContentCaller<Creators, ProviderHeadersHandler>,
        VideoContentRequest,
    ) {
        let caller = VideoContentCaller {
            providers: Creators::for_call(self.hosted.clone(), self.now.timestamp(), &input.kwargs),
            handler: ProviderHeadersHandler,
            redactor: self.caller.redactor.clone(),
            request_timeout: self.caller.request_timeout,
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
    // Remix and list read the same configs, redactor and timeout
    pub(super) fn deps<'deps, 'env>(
        &'deps self,
        configs: &'deps Eden,
        logging: &'deps mut LoggingState,
        env: &'deps PrePostEnv<'env>,
    ) -> VideoCallDeps<'deps, 'env> {
        VideoCallDeps {
            configs,
            logging,
            env,
            redactor: &self.caller.redactor,
            request_timeout_seconds: self.caller.request_timeout.as_secs_f64(),
        }
    }
}

#[async_trait]
impl Direct for Calls {
    async fn content(&self, fields: VideoOptions) -> Result<Vec<u8>, VideoRouterError> {
        let (input, mut logging) = self.prepare::<Content>(fields)?;
        let (caller, request) = self.content_call(input);
        match Box::pin(caller.avideo_content(request, None, &mut logging)).await {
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
        let transport = VideoRemixListTransport {
            source: self.caller.providers.clone(),
        };
        let env = self.env();
        let answer = Box::pin(avideo_remix(RemixRequest {
            transport: &transport,
            deps: self.deps(&self.hosted.eden, &mut logging, &env),
            call: &VideoRemixCall::from(input),
            client: None,
        }))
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
