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
pub(super) enum Failure {
    #[error(transparent)]
    Video(#[from] VideoError),
    #[error(transparent)]
    Shape(#[from] ResponseRewriteError),
    #[error("the route does not support this video operation")]
    Operation,
}

impl From<Failure> for ConfigFailure {
    fn from(error: Failure) -> Self {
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

impl VideoHttpConfig for OpenAi {
    type Error = Failure;

    fn validate_environment(&self, request: VideoEnvironment<'_>) -> Headers {
        self.headers(request.api_key, request.litellm_params)
    }

    fn get_complete_url(
        &self,
        _: &str,
        api_base: Option<&str>,
        _: &Params,
    ) -> Result<String, Failure> {
        Ok(complete_url(api_base))
    }

    fn transform_video_create_request(
        &self,
        _model: &str,
        _prompt: &str,
        _optional_params: &Params,
        _context: VideoRequestContext<'_>,
    ) -> Result<(Params, RequestFiles, String), Failure> {
        Err(Failure::Operation)
    }

    // ast-grep-ignore: no-long-names
    fn transform_video_create_response(
        &self,
        _model: &str,
        _reply: VideoReply<'_>,
        _request_data: Option<&Params>,
    ) -> Result<VideoObject, Failure> {
        Err(Failure::Operation)
    }

    // ast-grep-ignore: no-long-names
    fn transform_video_content_request(
        &self,
        video_id: &str,
        variant: Option<&str>,
        VideoRequestContext { api_base, .. }: VideoRequestContext<'_>,
    ) -> Result<(String, Params), Self::Error> {
        // The content transport selects GET when its request fields are empty.
        content_request(video_id, api_base, variant)
            .map(|(url, _)| (url, Params::new()))
            .map_err(Failure::Video)
    }

    // ast-grep-ignore: no-long-names
    fn transform_video_content_response(
        &self,
        raw_response: &UpstreamResponse,
        _logging_obj: &mut VideoLogging,
    ) -> Result<Vec<u8>, Failure> {
        // OpenAI's content GET hands every response body to the download route.
        Ok(raw_response.body.clone())
    }
}

type RequestParts = (String, remix::Params);

impl VideoRemixListConfig for OpenAi {
    fn validate_environment(&self, request: remix::VideoEnvironment<'_>) -> Headers {
        self.headers(request.api_key, request.litellm_params)
    }

    fn get_complete_url(
        &self,
        model: &str,
        api_base: Option<&str>,
        litellm_params: &Params,
    ) -> Result<String, ConfigFailure> {
        VideoHttpConfig::get_complete_url(self, model, api_base, litellm_params)
            .map_err(ConfigFailure::from)
    }

    fn transform_video_remix_request(
        &self,
        video_id: &str,
        prompt: &str,
        extra_body: Option<&remix::Params>,
        context: remix::VideoRequestContext<'_>,
    ) -> Result<RequestParts, ConfigFailure> {
        let body: VideoOptions = extra_body
            .map(transcode)
            .transpose()
            .map_err(Failure::from)?
            .unwrap_or_default();
        let (url, data) =
            remix_request(video_id, prompt, context.api_base, &body).map_err(Failure::from)?;
        Ok((url, transcode(&data).map_err(Failure::from)?))
    }

    fn transform_video_remix_response(
        &self,
        reply: remix::VideoReply<'_>,
    ) -> Result<VideoObject, ConfigFailure> {
        let video = remix_response(&reply.raw_response.body, reply.custom_llm_provider)
            .map_err(Failure::from)?;
        Ok(transcode(&video).map_err(Failure::from)?)
    }

    fn transform_video_list_request(
        &self,
        _query: remix::VideoListQuery<'_>,
        _context: remix::VideoRequestContext<'_>,
    ) -> Result<RequestParts, ConfigFailure> {
        Err(ConfigFailure::from(Failure::Operation))
    }

    fn transform_video_list_response(
        &self,
        _reply: remix::VideoReply<'_>,
    ) -> Result<Params, ConfigFailure> {
        Err(ConfigFailure::from(Failure::Operation))
    }

    fn get_error_class(
        &self,
        message: &str,
        status_code: u16,
        headers: ErrorHeaders,
    ) -> ProviderError {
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
        get_error_class(message, status_code, text)
    }
}
