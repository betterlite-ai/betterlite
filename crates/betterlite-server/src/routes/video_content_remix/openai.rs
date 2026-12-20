use betterlite_core::api::response_id_traversal::response_id::{ResponseRewriteError, transcode};
use betterlite_core::api::video_content_call::providers::{Selection, VideoContentProviders};
use betterlite_core::api::video_records::VideoObject;
use betterlite_core::api::video_remix_call::config::VideoConfigLookup;
use betterlite_core::api::video_remix_list_transport::config::VideoRemixListConfig;
use betterlite_core::api::video_remix_list_transport::error::{ConfigFailure, ErrorHeaders};
use betterlite_core::api::video_remix_list_transport::records as remix;
use betterlite_core::api::video_selection::{
    VideoConfigTag, error::VideoSelectionError, get_provider_video_config,
};
use betterlite_core::api::videos_http_transport::video_config::{
    Headers, Params, RequestFiles, VideoEnvironment, VideoHttpConfig, VideoLogging, VideoReply,
    VideoRequestContext,
};
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_models::decisions::Json;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::error::ProviderError;
use betterlite_openai::videos::VideoOptions;
use betterlite_openai::videos::config::{VideoCredentials, complete_url, validate_environment};
use betterlite_openai::videos::content::content_request;
use betterlite_openai::videos::error::{VideoError, get_error_class};
use betterlite_openai::videos::remix::{remix_request, remix_response};
use secrecy::{ExposeSecret as _, SecretString};
use std::collections::BTreeMap;
use thiserror::Error;

#[derive(Clone)]
pub(super) struct OpenAi {
    pub(super) client: ProxiedClient,
    pub(super) key: Option<SecretString>,
}

#[derive(Debug, Error)]
pub(super) enum TransformError {
    #[error(transparent)]
    Video(#[from] VideoError),
    #[error(transparent)]
    Shape(#[from] ResponseRewriteError),
    #[error("the route does not support this video operation")]
    Operation,
}

impl From<TransformError> for ConfigFailure {
    fn from(error: TransformError) -> Self {
        Self {
            source: Box::new(error),
        }
    }
}

impl OpenAi {
    fn headers(&self, api_key: Option<&SecretString>, params: Option<&Params>) -> Headers {
        let credentials = VideoCredentials {
            api_key: api_key.cloned(),
            params_api_key: params
                .and_then(|values| values.get("api_key"))
                .and_then(|value| {
                    if let Json::Text(text) = value {
                        Some(SecretString::from(text.clone()))
                    } else {
                        None
                    }
                }),
            global_api_key: None,
            openai_key: None,
            environment_api_key: self.key.clone(),
        };
        validate_environment(BTreeMap::new(), &credentials)
            .into_iter()
            .map(|(name, value)| (name, value.expose_secret().to_owned()))
            .collect()
    }
}

impl VideoContentProviders for OpenAi {
    type Config = Self;
    type Source = Self;

    fn video_config(
        &self,
        provider: ProviderId,
    ) -> Result<Selection<'_, Self>, VideoSelectionError> {
        let tag = get_provider_video_config(None, provider)?;
        Ok((tag == Some(VideoConfigTag::OpenAi)).then_some((self, self)))
    }
}

impl VideoConfigLookup for OpenAi {
    fn video_config(&self, tag: &VideoConfigTag) -> Option<&dyn VideoRemixListConfig> {
        if matches!(tag, VideoConfigTag::OpenAi) {
            Some(self)
        } else {
            None
        }
    }
}

type Transformed<T> = Result<T, TransformError>;

// Both OpenAI request transforms return a provider URL and JSON fields.
fn render(request: Result<(String, VideoOptions), VideoError>) -> Transformed<(String, Params)> {
    let (url, data) = request?;
    Ok((url, transcode(&data)?))
}

impl VideoHttpConfig for OpenAi {
    type Error = TransformError;

    fn validate_environment(&self, request: VideoEnvironment<'_>) -> Headers {
        self.headers(request.api_key, request.litellm_params)
    }

    fn get_complete_url(&self, _: &str, api_base: Option<&str>, _: &Params) -> Transformed<String> {
        Ok(complete_url(api_base))
    }

    fn transform_video_create_request(
        &self,
        _model: &str,
        _prompt: &str,
        _params: &Params,
        _context: VideoRequestContext<'_>,
    ) -> Transformed<(Params, RequestFiles, String)> {
        Err(TransformError::Operation)
    }

    // ast-grep-ignore: no-long-names
    fn transform_video_create_response(
        &self,
        _model: &str,
        _reply: VideoReply<'_>,
        _data: Option<&Params>,
    ) -> Transformed<VideoObject> {
        Err(TransformError::Operation)
    }

    // ast-grep-ignore: no-long-names
    fn transform_video_content_request(
        &self,
        id: &str,
        variant: Option<&str>,
        context: VideoRequestContext<'_>,
    ) -> Transformed<(String, Params)> {
        render(content_request(id, context.api_base, variant))
    }

    // ast-grep-ignore: no-long-names
    fn transform_video_content_response(
        &self,
        reply: &UpstreamResponse,
        _log: &mut VideoLogging,
    ) -> Transformed<Vec<u8>> {
        // OpenAI's content GET hands every response body to the download route.
        Ok(reply.body.clone())
    }
}

impl VideoRemixListConfig for OpenAi {
    fn validate_environment(&self, request: remix::VideoEnvironment<'_>) -> Headers {
        self.headers(request.api_key, request.litellm_params)
    }

    fn get_complete_url(
        &self,
        model: &str,
        api_base: Option<&str>,
        params: &Params,
    ) -> Result<String, ConfigFailure> {
        VideoHttpConfig::get_complete_url(self, model, api_base, params)
            .map_err(ConfigFailure::from)
    }

    fn transform_video_remix_request(
        &self,
        id: &str,
        prompt: &str,
        extra: Option<&Params>,
        context: remix::VideoRequestContext<'_>,
    ) -> Result<(String, Params), ConfigFailure> {
        let body: VideoOptions = extra
            .map(transcode)
            .transpose()
            .map_err(TransformError::from)?
            .unwrap_or_default();
        render(remix_request(id, prompt, context.api_base, &body)).map_err(ConfigFailure::from)
    }

    fn transform_video_remix_response(
        &self,
        reply: remix::VideoReply<'_>,
    ) -> Result<VideoObject, ConfigFailure> {
        let video = remix_response(&reply.raw_response.body, reply.custom_llm_provider)
            .map_err(TransformError::from)?;
        Ok(transcode(&video).map_err(TransformError::from)?)
    }

    fn transform_video_list_request(
        &self,
        _query: remix::VideoListQuery<'_>,
        _context: remix::VideoRequestContext<'_>,
    ) -> Result<(String, Params), ConfigFailure> {
        Err(ConfigFailure::from(TransformError::Operation))
    }

    fn transform_video_list_response(
        &self,
        _reply: remix::VideoReply<'_>,
    ) -> Result<Params, ConfigFailure> {
        Err(ConfigFailure::from(TransformError::Operation))
    }

    fn get_error_class(&self, message: &str, status: u16, headers: ErrorHeaders) -> ProviderError {
        let text = headers
            .into_iter()
            .filter_map(|(name, value)| {
                if let Json::Text(value_text) = value {
                    Some((name, value_text))
                } else {
                    None
                }
            })
            .collect();
        get_error_class(message, status, text)
    }
}
