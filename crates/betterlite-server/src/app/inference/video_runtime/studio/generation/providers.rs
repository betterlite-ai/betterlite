use std::{collections::BTreeMap, fmt::Display, io::Cursor, sync::Arc, time::Duration};

use betterlite_config::sections::settings::JsonValue;
use betterlite_context::owned_parameter_names::is_litellm_owned_kwarg;
use betterlite_core::api::video_generation_call::VideoGenerationRequest;
use betterlite_core::api::video_generation_call::call::VideoGenerationCaller;
use betterlite_core::api::video_generation_call::handler::TransportGenerationHandler;
use betterlite_core::api::video_router_calls::calls::VideoRouterError;
use betterlite_core::api::video_router_calls::types::{VideoCallArgs, VideoUpload};
use betterlite_core::api::videos_http_transport::params::optional_headers;
use betterlite_error::dispatch::{DispatchInput, RawException, dispatch};
use betterlite_error::error::{ErrorClass, details::ResponseDetails};
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::limits::check_headers;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody, text_headers};
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_models::decisions::Json as Field;
use betterlite_models::resolution::CatalogTables;
use betterlite_openai::videos::VideoOptions;
use betterlite_prompts::arguments::json::Json;
use betterlite_redact::secret::Redactor;
use betterlite_vertex::studio_identity::Headers;
use betterlite_vertex::studio_veo_operation::download::DownloadTransport;
use betterlite_vertex::studio_veo_operation::error::StudioVeoOperationError;
use betterlite_vertex::studio_veo_operation::records::{status_request, status_response};
use betterlite_vertex::studio_veo_request::environment::{KeySources, validate_environment};
use betterlite_vertex::studio_veo_request::error::StudioVeoError;
use betterlite_vertex::studio_veo_request::image::gemini_image;
use betterlite_vertex::studio_veo_request::url::complete_url;
use betterlite_vertex::vertex_veo_request::image::{B1120Mime, ImageInput};
use futures_util::FutureExt as _;
use http::{HeaderMap, HeaderName, HeaderValue, Method};
use secrecy::{ExposeSecret as _, SecretString};
use url::Url;

use super::super::{Lookup, Prepared, Providers, client};
use super::{Creation, Studio};

impl Providers {
    pub(in super::super) fn failure<Cause>(
        &self,
        cause: Cause,
        kind: &str,
        status: Option<u16>,
    ) -> VideoRouterError
    where
        Cause: Display,
    {
        let message = self.state.redactor.redact_string(&cause.to_string());
        let raw = RawException {
            model: String::new(),
            custom_llm_provider: "gemini".to_owned(),
            error_str: message.clone(),
            status_code: status,
            status_code_is_synthesized: false,
            message: Some(message.clone()),
            body: None,
            exception_type: kind.to_owned(),
        };
        let class = dispatch(&DispatchInput::Raw(Box::new(raw)), &self.state.redactor);
        VideoRouterError::Mapped { class, message }
    }

    pub(in super::super) fn operation_error(
        &self,
        error: &StudioVeoOperationError,
    ) -> VideoRouterError {
        let (kind, status) = match error {
            StudioVeoOperationError::Unsupported { .. } => ("NotImplementedError", None),
            StudioVeoOperationError::Provider { response, .. } => {
                ("HTTPStatusError", Some(response.status))
            }
            StudioVeoOperationError::Transport { .. } => ("RequestError", None),
            StudioVeoOperationError::ResponseTooLarge { .. }
            | StudioVeoOperationError::Json(_)
            | StudioVeoOperationError::MissingName
            | StudioVeoOperationError::NotComplete
            | StudioVeoOperationError::NoResponse
            | StudioVeoOperationError::NoSamples
            | StudioVeoOperationError::Url { .. }
            | StudioVeoOperationError::Usage(_) => ("ValueError", None),
        };
        self.failure(error, kind, status)
    }

    pub(in super::super) fn headers(
        &self,
        key: Option<&SecretString>,
        extra: &BTreeMap<String, String>,
        top_level: Option<BTreeMap<String, String>>,
    ) -> Result<HeaderMap, VideoRouterError> {
        let keys = KeySources {
            api_key: key,
            litellm_params_api_key: None,
        };
        let mut values =
            validate_environment(extra, keys, &self.state.config.sections.studio_identity)
                .map_err(|error| match error {
                    StudioVeoError::MissingApiKey => {
                        let message = error.to_string();
                        let details =
                            ResponseDetails::for_provider(message.clone(), None, "gemini");
                        VideoRouterError::Mapped {
                            class: ErrorClass::BadRequest(Box::new(details)),
                            message,
                        }
                    }
                    StudioVeoError::ImageNotAFile
                    | StudioVeoError::ImageRead(_)
                    | StudioVeoError::Parameters { .. } => {
                        self.failure(error, "ValueError", Some(400))
                    }
                })?;
        for (name, value) in top_level.unwrap_or_default() {
            values.insert(name, SecretString::from(value));
        }
        self.checked_headers(values)
    }

    pub(in super::super) fn checked_headers(
        &self,
        values: Headers,
    ) -> Result<HeaderMap, VideoRouterError> {
        if values.len() > 100 {
            return Err(self.failure(
                "extra_headers exceeds the header limit",
                "ValueError",
                Some(400),
            ));
        }
        let mut headers = HeaderMap::new();
        for (name, value) in values {
            let header = HeaderName::from_bytes(name.as_bytes())
                .map_err(|error| self.failure(error, "ValueError", Some(400)))?;
            let mut field = HeaderValue::from_str(value.expose_secret())
                .map_err(|error| self.failure(error, "ValueError", Some(400)))?;
            field.set_sensitive(true);
            let previous = headers
                .try_insert(header, field)
                .map_err(|error| self.failure(error, "ValueError", Some(400)))?;
            if previous.is_some() {
                return Err(self.failure("duplicate extra_headers", "ValueError", Some(400)));
            }
        }
        check_headers(&headers, self.state.shared.http.limits.header_bytes)
            .map_err(|error| self.failure(error, "ValueError", Some(400)))?;
        Ok(headers)
    }

    pub(in super::super) fn lookup(
        &self,
        fields: VideoOptions,
    ) -> Result<(String, String, HeaderMap, ProxiedClient), VideoRouterError> {
        let input: Lookup = serde_json::from_value(JsonValue::Object(fields))
            .map_err(|error| self.failure(error, "ValueError", Some(400)))?;
        let base = complete_url(
            "",
            input.api_base.as_deref(),
            &self.state.config.sections.studio_identity,
        );
        let headers = self.headers(
            input.api_key.as_ref(),
            &input.extra_headers.unwrap_or_default(),
            None,
        )?;
        let selected = client(&self.state, &self.pool, input.ssl_verify)
            .map_err(|error| self.failure(error, "RequestError", None))?;
        Ok((input.video_id, base, headers, selected))
    }

    pub(in super::super) async fn poll(
        &self,
        fields: VideoOptions,
    ) -> Result<JsonValue, VideoRouterError> {
        let (id, base, headers, selected) = self.lookup(fields)?;
        let status = status_request(&id, &base);
        let url =
            Url::parse(&status.url).map_err(|error| self.failure(error, "ValueError", None))?;
        let request = OutboundRequest {
            url,
            method: Method::GET,
            headers,
            deadline: selected.limits.read_timeout,
            body: RequestBody::Empty,
            query: Vec::new(),
        };
        let response = DownloadTransport::send(&selected, request)
            .await
            .map_err(|error| self.failure(error, "RequestError", None))?;
        if !(200..300).contains(&response.status) {
            return Err(self.failure(
                str::from_utf8(&response.body).unwrap_or("invalid Studio error body"),
                "HTTPStatusError",
                Some(response.status),
            ));
        }
        let record = status_response(&response.body, Some("gemini"))
            .map_err(|error| self.operation_error(&error))?;
        serde_json::to_value(record).map_err(|error| self.failure(error, "ValueError", None))
    }

    pub(super) fn generation(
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

    pub(in super::super) async fn create(
        &self,
        args: VideoCallArgs,
    ) -> Result<JsonValue, VideoRouterError> {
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
