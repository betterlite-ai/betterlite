use std::sync::Arc;

use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::bfl::edit::media::SuppliedMedia;
use betterlite_core::api::video_generation_call::call::VideoGenerationCaller;
use betterlite_core::api::video_generation_call::handler::TransportGenerationHandler;
use betterlite_core::api::video_generation_call::{DEFAULT_MODEL, VideoGenerationRequest};
use betterlite_core::api::video_list_call::{ListRequest, VideoListCall, avideo_list};
use betterlite_core::api::video_remix_call::config::DEFAULT_TIMEOUT_SECONDS;
use betterlite_core::api::video_remix_list_transport::VideoRemixListTransport;
use betterlite_core::api::video_router_calls::calls::VideoRouterError;
use betterlite_core::api::video_router_calls::types::{VideoCallArgs, VideoUpload};
use betterlite_core::api::videos_http_transport::video_config::{
    Headers, Params, RequestFiles, VideoEnvironment,
};
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_models::controls::json_value::JsonValue as Metadata;
use betterlite_models::decisions::Json;
use betterlite_models::resolution::{CatalogTables, ResolutionContext, ResolutionRequest, resolve};
use betterlite_openai::edenai_common::PROVIDER;
use betterlite_openai::videos::VideoOptions;
use futures_util::FutureExt as _;
use indexmap::IndexMap;
use secrecy::SecretString;
use serde::Deserialize;

use super::Calls;
use super::queue::Eden;
use super::sdk::{call_failure, rejected};
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::api::video_records::VideoObject;
use betterlite_core::api::video_remix_call::config::VideoConfigLookup;
use betterlite_core::api::video_remix_list_transport::{
    config::VideoRemixListConfig,
    error::{ConfigFailure, ErrorHeaders},
    openai::config_failure,
    records as remix,
};
use betterlite_core::api::video_selection::VideoConfigTag;
use betterlite_openai::edenai_videos;
use betterlite_openai::error::ProviderError;
use betterlite_openai::openai_video_identifiers::multipart::MediaBody;

use super::openai::{Failure, form_parts};

impl Eden {
    pub(super) fn video_form(
        &self,
        model: &str,
        prompt: &str,
        base: &str,
        params: &Params,
    ) -> Result<(Params, RequestFiles, String), Failure> {
        let options = transcode(params)?;
        let upload = self.openai.upload.as_ref();
        let media = upload.map(|clip| MediaBody::Bytes(&clip.bytes));
        let form = edenai_videos::create_request(model, prompt, base, &options, media);
        form_parts(&form.fields, form.files, form.api_base)
    }
}

// video_generation's declared arguments; every other key is one of its loose keywords
#[derive(Deserialize)]
struct Generation {
    prompt: String,
    model: Option<String>,
    seconds: Option<String>,
    size: Option<String>,
    user: Option<String>,
    timeout: Option<f64>,
    custom_llm_provider: Option<String>,
    extra_headers: Option<Headers>,
    extra_query: Option<Params>,
    extra_body: Option<Params>,
    #[serde(flatten)]
    kwargs: Params,
}

impl Generation {
    fn request(self, upload: Option<&VideoUpload>) -> VideoGenerationRequest {
        let mut request = VideoGenerationRequest::new(self.prompt);
        request.model = self.model;
        request.seconds = self.seconds;
        request.size = self.size;
        request.user = self.user;
        request.timeout = self.timeout.or(request.timeout);
        request.custom_llm_provider = self.custom_llm_provider;
        request.extra_headers = self.extra_headers;
        request.extra_query = self.extra_query;
        request.extra_body = self.extra_body;
        request.kwargs = self.kwargs;
        // the route's file part replaces any input_reference text the form carried
        if upload.is_some() {
            request.kwargs.shift_remove("input_reference");
        }
        request.input_reference = upload.map(|file| SuppliedMedia::Bytes(file.bytes.clone()));
        request
    }
}

// avideo_list's declared arguments: the route never sets after, limit or order, so query_params stays a loose keyword
#[derive(Deserialize)]
struct Listing {
    api_key: Option<String>,
    timeout: Option<f64>,
    custom_llm_provider: Option<String>,
    extra_headers: Option<Headers>,
    extra_query: Option<Params>,
    extra_body: Option<Params>,
    mock_response: Option<Json>,
    litellm_metadata: Option<IndexMap<String, Metadata>>,
    litellm_call_id: Option<String>,
    user: Option<String>,
    #[serde(flatten)]
    extra: Params,
}

impl From<Listing> for VideoListCall {
    fn from(input: Listing) -> Self {
        Self {
            after: None,
            limit: None,
            order: None,
            custom_llm_provider: input.custom_llm_provider,
            api_key: input.api_key.map(SecretString::from),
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

pub(super) fn eden_generation(
    request: &VideoGenerationRequest,
    resolution: &ResolutionContext<'_>,
) -> bool {
    let target = ResolutionRequest {
        model: request
            .model
            .as_deref()
            .filter(|model| !model.is_empty())
            .unwrap_or(DEFAULT_MODEL),
        custom_llm_provider: request.custom_llm_provider.as_deref(),
        api_base: None,
        api_key: None,
    };
    resolve(&target, resolution).is_ok_and(|found| found.provider.slug() == PROVIDER)
}

pub(super) async fn generation(
    calls: &Calls,
    args: VideoCallArgs,
) -> Result<JsonValue, VideoRouterError> {
    let (input, mut logging) = calls.prepare::<Generation>(args.fields)?;
    let upload = args.uploads.into_iter().next();
    let request = input.request(upload.as_ref());
    let tables = CatalogTables::new(Arc::clone(&calls.state.shared.model_cost));
    let snapshot = tables.model_cost.load();
    let resolution = tables.context(&snapshot);
    let selected = eden_generation(&request, &resolution);
    let mock = request.kwargs.get("mock_response");
    let eden = calls.eden(selected, &request.kwargs, None, mock).await?;
    let policy = &calls.state.config.sections.drop_params.policy;
    let caller = VideoGenerationCaller {
        providers: calls.creators(eden, &request.kwargs, upload),
        handler: TransportGenerationHandler,
        redactor: calls.caller.redactor.clone(),
        request_timeout: calls.caller.request_timeout,
        drop_params: policy.global_drop_params,
    };
    let env = calls.env();
    let context = LogContext {
        state: logging.state()?,
        env: &env,
    };
    let video = caller
        .avideo_generation(request, None, &resolution, context)
        .boxed()
        .await
        .map_err(|failure| VideoRouterError::Mapped {
            class: failure.class,
            message: failure.error.to_string(),
        })?;
    serde_json::to_value(video).map_err(|error| rejected(error.to_string()))
}

pub(super) async fn list(
    calls: &Calls,
    fields: VideoOptions,
) -> Result<JsonValue, VideoRouterError> {
    let (input, mut logging) = calls.prepare::<Listing>(fields)?;
    let call = VideoListCall::from(input);
    let selected = call.custom_llm_provider.as_deref() == Some(PROVIDER);
    let eden = calls
        .eden(
            selected,
            &call.extra,
            call.api_key.as_ref(),
            call.mock_response.as_ref(),
        )
        .await?;
    let transport = VideoRemixListTransport {
        source: calls.caller.providers.clone(),
    };
    let env = calls.env();
    let tables = CatalogTables::new(Arc::clone(&calls.state.shared.model_cost));
    let snapshot = tables.model_cost.load();
    let resolution = tables.context(&snapshot);
    let request = ListRequest {
        transport: &transport,
        deps: calls.deps(&eden, logging.state()?, &env),
        call: &call,
        client: None,
    };
    let page = avideo_list(request, &resolution)
        .boxed()
        .await
        .map_err(call_failure)?;
    serde_json::to_value(page).map_err(|error| rejected(error.to_string()))
}

impl VideoConfigLookup for Eden {
    fn video_config(&self, tag: &VideoConfigTag) -> Option<&dyn VideoRemixListConfig> {
        if matches!(tag, VideoConfigTag::EdenAi) {
            return Some(self);
        }
        self.openai.video_config(tag)
    }
}

impl VideoRemixListConfig for Eden {
    fn validate_environment(&self, request: remix::VideoEnvironment<'_>) -> Headers {
        self.headers(VideoEnvironment {
            model: request.model,
            headers: request.headers,
            api_key: request.api_key,
            litellm_params: request.litellm_params,
        })
        .unwrap_or_default()
    }

    fn get_complete_url(
        &self,
        model: &str,
        base: Option<&str>,
        params: &Params,
    ) -> Result<String, ConfigFailure> {
        self.url(model, base, params).map_err(config_failure)
    }

    fn transform_video_remix_request(
        &self,
        id: &str,
        prompt: &str,
        body: Option<&Params>,
        context: remix::VideoRequestContext<'_>,
    ) -> Result<(String, Params), ConfigFailure> {
        self.openai
            .transform_video_remix_request(id, prompt, body, context)
    }

    fn transform_video_remix_response(
        &self,
        reply: remix::VideoReply<'_>,
    ) -> Result<VideoObject, ConfigFailure> {
        self.openai.transform_video_remix_response(reply)
    }

    fn transform_video_list_request(
        &self,
        query: remix::VideoListQuery<'_>,
        context: remix::VideoRequestContext<'_>,
    ) -> Result<(String, Params), ConfigFailure> {
        self.openai.transform_video_list_request(query, context)
    }

    fn transform_video_list_response(
        &self,
        reply: remix::VideoReply<'_>,
    ) -> Result<Params, ConfigFailure> {
        let list = edenai_videos::list_response(reply.raw_response, reply.custom_llm_provider)
            .map_err(config_failure)?;
        transcode(&list).map_err(config_failure)
    }

    fn get_error_class(&self, message: &str, status: u16, headers: ErrorHeaders) -> ProviderError {
        self.openai.get_error_class(message, status, headers)
    }
}
