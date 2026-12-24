use std::sync::Arc;

use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::bfl::edit::media::SuppliedMedia;
use betterlite_core::api::video_generation_call::VideoGenerationRequest;
use betterlite_core::api::video_generation_call::call::VideoGenerationCaller;
use betterlite_core::api::video_generation_call::handler::TransportGenerationHandler;
use betterlite_core::api::video_list_call::{ListRequest, VideoListCall, avideo_list};
use betterlite_core::api::video_remix_call::config::DEFAULT_TIMEOUT_SECONDS;
use betterlite_core::api::video_remix_list_transport::VideoRemixListTransport;
use betterlite_core::api::video_router_calls::calls::VideoRouterError;
use betterlite_core::api::video_router_calls::types::{VideoCallArgs, VideoUpload};
use betterlite_core::api::videos_http_transport::video_config::{Headers, Params};
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_models::controls::json_value::JsonValue as Metadata;
use betterlite_models::decisions::Json;
use betterlite_models::resolution::CatalogTables;
use betterlite_openai::videos::VideoOptions;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use indexmap::IndexMap;
use secrecy::SecretString;
use serde::Deserialize;

use super::creation::{Creator, Creators};
use super::sdk::{Calls, rejected};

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

impl Calls {
    pub(super) async fn generation(
        &self,
        args: VideoCallArgs,
    ) -> Result<JsonValue, VideoRouterError> {
        let (input, mut logging) = self.prepare::<Generation>(args.fields)?;
        let upload = args.uploads.into_iter().next();
        let request = input.request(upload.as_ref());
        let mut hosted = self.hosted.clone();
        hosted.openai.upload = upload;
        let caller = VideoGenerationCaller {
            providers: Creators {
                openai: Creator::OpenAi(hosted.openai.clone()),
                hosted: Creator::Hosted(hosted),
            },
            handler: TransportGenerationHandler,
            redactor: Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH)
                .map_err(|error| rejected(error.to_string()))?,
            request_timeout: self.caller.request_timeout,
            drop_params: self.drop_params,
        };
        let tables = CatalogTables::new(Arc::clone(&self.catalog));
        let env = self.env();
        let context = LogContext {
            state: &mut logging,
            env: &env,
        };
        let video = Box::pin(caller.avideo_generation(request, None, &tables.context(), context))
            .await
            .map_err(|failure| VideoRouterError::Mapped {
                class: failure.class,
                message: failure.error.to_string(),
            })?;
        serde_json::to_value(video).map_err(|error| rejected(error.to_string()))
    }

    pub(super) async fn list(&self, fields: VideoOptions) -> Result<JsonValue, VideoRouterError> {
        let (input, mut logging) = self.prepare::<Listing>(fields)?;
        let transport = VideoRemixListTransport {
            source: self.caller.providers.clone(),
        };
        let env = self.env();
        let tables = CatalogTables::new(Arc::clone(&self.catalog));
        let request = ListRequest {
            transport: &transport,
            deps: self.deps(&mut logging, &env),
            call: &VideoListCall::from(input),
            client: None,
        };
        let page = Box::pin(avideo_list(request, &tables.context()))
            .await
            .map_err(|failure| VideoRouterError::Mapped {
                class: failure.class,
                message: failure.error.to_string(),
            })?;
        serde_json::to_value(page).map_err(|error| rejected(error.to_string()))
    }
}
