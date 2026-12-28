mod errors;

use std::collections::BTreeMap;
use std::io::Cursor;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::api::video_router_calls::calls::VideoRouterError;
use betterlite_core::api::video_router_calls::types::{VideoCallArgs, VideoUpload};
use betterlite_core::api::video_selection::{VideoConfigTag, get_provider_video_config};
use betterlite_core::operation::video_content::Direct;
use betterlite_core::operation::video_generation::Job;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::openai_video_identifiers::ids::decode_video_id_with_provider;
use betterlite_openai::videos::VideoOptions;
use betterlite_prompts::arguments::json::{Json, Object};
use betterlite_vertex::studio_veo_operation::download::{
    ContentLookup, DownloadTransport, content_request, download_content,
};
use betterlite_vertex::studio_veo_operation::error::StudioVeoOperationError;
use betterlite_vertex::studio_veo_operation::records::{
    VideoContext, create_response, status_request, status_response,
};
use betterlite_vertex::studio_veo_operation::unsupported::UnsupportedOperation;
use betterlite_vertex::studio_veo_request::create::{CreateForm, CreateInput, create_request};
use betterlite_vertex::studio_veo_request::environment::{KeySources, validate_environment};
use betterlite_vertex::studio_veo_request::error::StudioVeoError;
use betterlite_vertex::studio_veo_request::params::{MapInput, Reference, map_openai_params};
use betterlite_vertex::studio_veo_request::url::complete_url;
use betterlite_vertex::vertex_veo_request::image::{B1120Mime, ImageInput};
use http::{HeaderMap, HeaderName, HeaderValue, Method};
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use url::Url;

use crate::state::ServerState;

pub(super) struct Providers {
    pub(super) state: Arc<ServerState>,
    pub(super) other: Arc<dyn Direct>,
}

#[derive(Deserialize)]
struct Options {
    api_key: Option<SecretString>,
    api_base: Option<String>,
    timeout: Option<f64>,
    model: Option<String>,
    video_id: Option<String>,
    prompt: Option<String>,
    size: Option<String>,
    seconds: Option<String>,
    resolution: Option<Json>,
    input_reference: Option<Json>,
    extra_headers: Option<BTreeMap<String, String>>,
    extra_body: Option<Object>,
}

struct Connection {
    base: String,
    headers: HeaderMap,
    deadline: Duration,
}

fn studio(fields: &VideoOptions) -> bool {
    let model = fields.get("model").and_then(JsonValue::as_str);
    let provider = fields
        .get("custom_llm_provider")
        .and_then(JsonValue::as_str)
        .map(str::to_owned)
        .or_else(|| {
            let video = fields.get("video_id")?.as_str()?;
            decode_video_id_with_provider(video).custom_llm_provider
        })
        .or_else(|| model?.split_once('/').map(|(prefix, _)| prefix.to_owned()));
    let Some(id) = provider.and_then(|name| name.parse::<ProviderId>().ok()) else {
        return false;
    };
    matches!(
        get_provider_video_config(model, id),
        Ok(Some(VideoConfigTag::Gemini))
    )
}

impl Providers {
    fn connection(&self, fields: VideoOptions) -> Result<(Connection, Options), VideoRouterError> {
        let settings = &self.state.config.sections;
        let identity = &settings.studio_identity;
        let mut options: Options = serde_json::from_value(JsonValue::Object(fields))
            .map_err(|error| self.failure(error, "ValueError", None))?;
        let keys = KeySources {
            api_key: options.api_key.as_ref(),
            litellm_params_api_key: None,
        };
        let values = validate_environment(
            &options.extra_headers.take().unwrap_or_default(),
            keys,
            identity,
        )
        .map_err(|error| self.failure(error, "ValueError", None))?;
        let mut headers = HeaderMap::new();
        for (name, value) in values {
            let key = HeaderName::from_bytes(name.as_bytes())
                .map_err(|error| self.failure(error, "ValueError", None))?;
            let mut field = HeaderValue::from_str(value.expose_secret())
                .map_err(|error| self.failure(error, "ValueError", None))?;
            field.set_sensitive(true);
            headers.insert(key, field);
        }
        let seconds = options
            .timeout
            .unwrap_or(settings.routing_timeouts.global.seconds);
        let deadline = Duration::try_from_secs_f64(seconds)
            .map_err(|error| self.failure(error, "ValueError", None))?;
        let base = complete_url("", options.api_base.as_deref(), identity);
        Ok((
            Connection {
                base,
                headers,
                deadline,
            },
            options,
        ))
    }

    async fn exchange(
        &self,
        connection: Connection,
        endpoint: &str,
        method: Method,
        body: RequestBody,
    ) -> Result<Vec<u8>, VideoRouterError> {
        let url = Url::parse(endpoint).map_err(|error| self.failure(error, "ValueError", None))?;
        let request = OutboundRequest {
            url,
            method,
            headers: connection.headers,
            deadline: connection.deadline,
            body,
            query: Vec::new(),
        };
        let response = DownloadTransport::send(&self.state.shared.http, request)
            .await
            .map_err(|error| self.failure(error, "RequestError", None))?;
        if !(200..300).contains(&response.status) {
            return Err(self.failure(
                str::from_utf8(&response.body).unwrap_or("invalid Studio error body"),
                "HTTPStatusError",
                Some(response.status),
            ));
        }
        Ok(response.body)
    }

    async fn create(
        &self,
        connection: Connection,
        mut options: Options,
        upload: Option<&VideoUpload>,
    ) -> Result<JsonValue, VideoRouterError> {
        let settings = &self.state.config.sections;
        let name = options
            .model
            .take()
            .ok_or_else(|| self.failure("missing model", "ValueError", None))?;
        let model = name.strip_prefix("gemini/").unwrap_or(&name);
        let url = complete_url(model, Some(&connection.base), &settings.studio_identity);
        let form = create_form(options, upload, &url)
            .map_err(|error| self.failure(error, "ValueError", None))?;
        let data =
            transcode(&form.body).map_err(|error| self.failure(error, "ValueError", None))?;
        let body = serde_json::to_vec(&form.body)
            .map_err(|error| self.failure(error, "ValueError", None))?;
        let bytes = self
            .exchange(connection, &form.url, Method::POST, RequestBody::Json(body))
            .await?;
        let context = VideoContext {
            provider: Some("gemini"),
            request_data: Some(&data),
            settings: &settings.vertex_credential_sources,
        };
        let record = create_response(model, &bytes, &context)
            .map_err(|error| self.operation_error(&error))?;
        serde_json::to_value(record).map_err(|error| self.failure(error, "ValueError", None))
    }
}

fn create_form(
    options: Options,
    upload: Option<&VideoUpload>,
    url: &str,
) -> Result<CreateForm, StudioVeoError> {
    let mut image = upload.map(|file| Cursor::new(file.bytes.as_slice()));
    let input_reference = match (image.as_mut(), options.input_reference) {
        (Some(file), _) => Reference::Image(ImageInput::File(file)),
        (None, Some(value)) => Reference::Image(ImageInput::Json(value)),
        (None, None) => Reference::Absent,
    };
    let mapped = map_openai_params(MapInput {
        input_reference,
        image: None,
        size: options.size,
        seconds: options.seconds,
        resolution: options.resolution,
        options: options.extra_body.unwrap_or_default(),
    });
    let input = CreateInput {
        prompt: options.prompt.as_deref().unwrap_or_default(),
        api_base: url,
        mapped,
    };
    create_request(input, &B1120Mime)
}

#[async_trait]
impl Direct for Providers {
    async fn content(&self, fields: VideoOptions) -> Result<Vec<u8>, VideoRouterError> {
        if !studio(&fields) {
            return self.other.content(fields).await;
        }
        let (connection, options) = self.connection(fields)?;
        let lookup = ContentLookup {
            video_id: options.video_id.as_deref().unwrap_or_default(),
            api_base: &connection.base,
            headers: &connection.headers,
            deadline: connection.deadline,
        };
        let client = &self.state.shared.http;
        let request = content_request(&lookup, client)
            .await
            .map_err(|error| self.operation_error(&error))?;
        download_content(request, client)
            .await
            .map_err(|error| self.operation_error(&error))
    }

    async fn remix(&self, fields: VideoOptions) -> Result<JsonValue, VideoRouterError> {
        if studio(&fields) {
            return Err(self.operation_error(&StudioVeoOperationError::from(
                UnsupportedOperation::RemixRequest,
            )));
        }
        self.other.remix(fields).await
    }

    async fn call(&self, job: Job, args: VideoCallArgs) -> Result<JsonValue, VideoRouterError> {
        if !studio(&args.fields) {
            return self.other.call(job, args).await;
        }
        match job {
            Job::Generation => {
                let (connection, options) = self.connection(args.fields)?;
                self.create(connection, options, args.uploads.first()).await
            }
            Job::List => Err(self.operation_error(&StudioVeoOperationError::from(
                UnsupportedOperation::ListRequest,
            ))),
            Job::Status => {
                let (connection, options) = self.connection(args.fields)?;
                let status = status_request(
                    options.video_id.as_deref().unwrap_or_default(),
                    &connection.base,
                );
                let bytes = self
                    .exchange(connection, &status.url, Method::GET, RequestBody::Empty)
                    .await?;
                let record = status_response(&bytes, Some("gemini"))
                    .map_err(|error| self.operation_error(&error))?;
                serde_json::to_value(record)
                    .map_err(|error| self.failure(error, "ValueError", None))
            }
        }
    }
}
