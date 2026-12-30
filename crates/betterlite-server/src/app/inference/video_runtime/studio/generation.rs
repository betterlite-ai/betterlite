use std::{collections::BTreeMap, io::Cursor, sync::Arc, time::Duration};

use betterlite_config::sections::{
    settings::JsonValue, studio_identity::Settings, vertex_credential_sources::VertexSettings,
};
use betterlite_context::owned_parameter_names::is_litellm_owned_kwarg;
use betterlite_core::api::bfl::edit::media::SuppliedMedia;
use betterlite_core::api::response_id_traversal::response_id::{ResponseRewriteError, transcode};
use betterlite_core::api::video_generation_call::VideoGenerationRequest;
use betterlite_core::api::video_generation_call::call::VideoGenerationCaller;
use betterlite_core::api::video_generation_call::handler::TransportGenerationHandler;
use betterlite_core::api::video_generation_call::providers::{
    VideoGenerationConfig, VideoGenerationProviders, openai_video_params,
};
// ast-grep-ignore: no-long-names - shared generation options type
use betterlite_core::api::video_records::VideoCreateOptionalRequestParams as Options;
use betterlite_core::api::video_records::VideoObject;
use betterlite_core::api::video_router_calls::calls::VideoRouterError;
use betterlite_core::api::video_router_calls::types::{VideoCallArgs, VideoUpload};
use betterlite_core::api::video_selection::VideoConfigTag;
use betterlite_core::api::videos_http_transport::client::{
    ClientError, ClientRequest, ClientSource,
};
use betterlite_core::api::videos_http_transport::params::optional_headers;
use betterlite_core::api::videos_http_transport::video_config::{
    Headers, Params, RequestFiles, VideoEnvironment, VideoHttpConfig, VideoLogging, VideoReply,
    VideoRequestContext,
};
use betterlite_http::proxy::outbound::text_headers;
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_models::decisions::Json as Field;
use betterlite_models::resolution::CatalogTables;
use betterlite_prompts::arguments::json::{Json, Object};
use betterlite_redact::secret::Redactor;
use betterlite_vertex::studio_veo_operation::error::StudioVeoOperationError;
use betterlite_vertex::studio_veo_operation::records::{VideoContext, create_response};
use betterlite_vertex::studio_veo_request::create::{CreateInput, create_request};
use betterlite_vertex::studio_veo_request::error::StudioVeoError;
use betterlite_vertex::studio_veo_request::image::gemini_image;
use betterlite_vertex::studio_veo_request::params::{
    MapInput, MappedParams, Reference, map_openai_params,
};
use betterlite_vertex::studio_veo_request::url::complete_url;
use betterlite_vertex::vertex_veo_request::image::{B1120Mime, ImageInput};
use futures_util::FutureExt as _;
use secrecy::SecretString;
use serde::Deserialize;
use thiserror::Error;

use super::{Prepared, Providers, client};

#[derive(Deserialize)]
pub(crate) struct Creation {
    prompt: String,
    model: String,
    api_key: Option<SecretString>,
    timeout: Option<f64>,
    user: Option<String>,
    extra_headers: Option<BTreeMap<String, String>>,
    extra_body: Option<Params>,
    #[serde(flatten)]
    kwargs: Params,
}

#[derive(Deserialize)]
struct Parameters {
    image: Option<Json>,
    #[serde(flatten)]
    options: Object,
}

#[derive(Debug, Error)]
enum Failure {
    #[error(transparent)]
    Request(#[from] StudioVeoError),
    #[error(transparent)]
    Response(#[from] StudioVeoOperationError),
    #[error(transparent)]
    Fields(#[from] ResponseRewriteError),
    #[error("Studio content requires an operation lookup")]
    Lookup,
}

// Keep the full server state out of the SDK's generic transport future.
struct Studio<'call> {
    identity: &'call Settings,
    vertex: &'call VertexSettings,
    clients: &'call dyn ClientSource<Client = ProxiedClient>,
    image: Option<Field>,
    headers: Headers,
    overrides: Params,
}

impl Providers {
    fn generation(
        &self,
        input: Creation,
        upload: Option<VideoUpload>,
    ) -> Result<(Studio<'_>, VideoGenerationRequest), VideoRouterError> {
        let mut request = VideoGenerationRequest::new(input.prompt);
        request.model = Some(input.model);
        request.custom_llm_provider = Some("gemini".to_owned());
        request.user = input.user;
        request.timeout = input.timeout.or(request.timeout);
        request.kwargs = input.kwargs;
        // The SDK's extra_body record is string-only. Keep typed overrides on this call's config.
        let mut overrides = input.extra_body.unwrap_or_default();
        overrides
            .retain(|name, value| !matches!(value, Field::Null) && !is_litellm_owned_kwarg(name));
        // Validate the final header set before the SDK's infallible environment callback.
        let mapped = optional_headers(&overrides)
            .map_err(|error| self.failure(error, "ValueError", Some(400)))?;
        let extra = mapped.into_iter().collect();
        let headers = self.headers(input.api_key.as_ref(), &extra, input.extra_headers)?;
        request.kwargs.extend(overrides.clone());

        let image = if let Some(file) = upload {
            request.kwargs.shift_remove("input_reference");
            let mut reader = Cursor::new(file.bytes);
            let fields = gemini_image(ImageInput::File(&mut reader), &B1120Mime)
                .map_err(|error| self.failure(error, "ValueError", Some(400)))?;
            Some(Field::from(&Json::Object(fields)))
        } else {
            None
        };
        let providers = Studio {
            identity: &self.state.config.sections.studio_identity,
            vertex: &self.state.config.sections.vertex_credential_sources,
            clients: self,
            headers: text_headers(&headers),
            image,
            overrides,
        };
        Ok((providers, request))
    }

    pub(super) async fn create(&self, args: VideoCallArgs) -> Result<JsonValue, VideoRouterError> {
        let Prepared {
            input,
            mut logging,
            env,
        } = self.other.prepare_generation(args.fields)?;
        let (providers, request) = self.generation(input, args.uploads.into_iter().next())?;
        let settings = &self.state.config.sections;
        let caller = VideoGenerationCaller {
            providers,
            handler: TransportGenerationHandler,
            redactor: Redactor::clone(&self.state.redactor),
            request_timeout: Duration::try_from_secs_f64(settings.routing_timeouts.global.seconds)
                .map_err(|error| self.failure(error, "ValueError", Some(400)))?,
            drop_params: settings.drop_params.policy.global_drop_params,
        };
        let tables = CatalogTables::new(Arc::clone(&self.state.shared.model_cost));
        let snapshot = tables.model_cost.load();
        let resolution = tables.context(&snapshot);
        let context = LogContext {
            state: logging.state()?,
            env: &env,
        };
        let video = caller
            .avideo_generation(request, None, &resolution, context)
            .boxed()
            .await
            .map_err(|error| VideoRouterError::Mapped {
                class: error.class,
                message: error.error.to_string(),
            })?;
        serde_json::to_value(video).map_err(|error| self.failure(error, "ValueError", None))
    }
}

impl VideoGenerationProviders for Studio<'_> {
    type Config = Self;
    type Source = Self;

    fn video_config(&self, tag: &VideoConfigTag) -> Option<(&Self, &Self)> {
        matches!(tag, VideoConfigTag::Gemini).then_some((self, self))
    }
}

impl ClientSource for Studio<'_> {
    type Client = ProxiedClient;
    fn client(&self, request: ClientRequest<'_>) -> Result<Self::Client, ClientError> {
        self.clients.client(request)
    }
}

impl VideoGenerationConfig for Studio<'_> {
    fn map_openai_params(&self, options: &Options, _model: &str, _drop_params: bool) -> Params {
        let mut params = openai_video_params(options);
        params.retain(|name, _| !matches!(name.as_str(), "size" | "seconds"));
        if let Some(image) = &self.image {
            params.insert("image".to_owned(), image.clone());
        }
        if let (None, Some(SuppliedMedia::Text(text))) = (&self.image, &options.input_reference) {
            params.insert("image".to_owned(), Field::Text(text.clone()));
        }
        let mapped = map_openai_params(MapInput {
            input_reference: Reference::Absent,
            image: None,
            size: options.size.clone(),
            seconds: options.seconds.clone(),
            resolution: options.resolution.clone().map(Json::Text),
            options: Object::new(),
        });
        for (name, value) in mapped.options {
            params.insert(name, Field::from(&value));
        }
        params.extend(self.overrides.clone());
        params
    }
}

impl VideoHttpConfig for Studio<'_> {
    type Error = Failure;

    fn validate_environment(&self, _request: VideoEnvironment<'_>) -> Headers {
        self.headers.clone()
    }

    fn get_complete_url(
        &self,
        model: &str,
        api_base: Option<&str>,
        _params: &Params,
    ) -> Result<String, Failure> {
        Ok(complete_url(model, api_base, self.identity))
    }

    fn transform_video_create_request(
        &self,
        _model: &str,
        prompt: &str,
        optional_params: &Params,
        context: VideoRequestContext<'_>,
    ) -> Result<(Params, RequestFiles, String), Failure> {
        let options: Parameters = transcode(optional_params)?;
        let mapped = MappedParams {
            image: options.image.map(ImageInput::Json),
            options: options.options,
        };
        let input = CreateInput {
            prompt,
            api_base: context.api_base,
            mapped,
        };
        let form = create_request(input, &B1120Mime)?;
        Ok((transcode(&form.body)?, Vec::new(), form.url))
    }

    // ast-grep-ignore: no-long-names - required by VideoHttpConfig
    fn transform_video_create_response(
        &self,
        model: &str,
        reply: VideoReply<'_>,
        request_data: Option<&Params>,
    ) -> Result<VideoObject, Failure> {
        let data = request_data.map(transcode).transpose()?;
        let context = VideoContext {
            provider: reply.custom_llm_provider,
            request_data: data.as_ref(),
            settings: self.vertex,
        };
        let record = create_response(model, &reply.raw_response.body, &context)?;
        Ok(transcode(&record)?)
    }

    // ast-grep-ignore: no-long-names - required by VideoHttpConfig
    fn transform_video_content_request(
        &self,
        _video_id: &str,
        _variant: Option<&str>,
        _context: VideoRequestContext<'_>,
    ) -> Result<(String, Params), Failure> {
        Err(Failure::Lookup)
    }

    // ast-grep-ignore: no-long-names - required by VideoHttpConfig
    fn transform_video_content_response(
        &self,
        raw_response: &UpstreamResponse,
        _logging_obj: &mut VideoLogging,
    ) -> Result<Vec<u8>, Failure> {
        Ok(raw_response.body.clone())
    }
}

impl ClientSource for Providers {
    type Client = ProxiedClient;

    fn client(&self, request: ClientRequest<'_>) -> Result<Self::Client, ClientError> {
        client(&self.state, &self.pool, request.ssl_verify)
    }
}

mod tests;
