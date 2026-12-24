use betterlite_core::api::response_id_traversal::response_id::{ResponseRewriteError, transcode};
use betterlite_core::api::video_content_call::providers::{Selection, VideoContentProviders};
use betterlite_core::api::video_records::VideoObject;
use betterlite_core::api::video_remix_call::config::VideoConfigLookup;
use betterlite_core::api::video_remix_list_transport::config::VideoRemixListConfig;
use betterlite_core::api::video_remix_list_transport::error::{ConfigFailure, ErrorHeaders};
use betterlite_core::api::video_remix_list_transport::openai::{
    list as openai_list, remix as openai_remix, text_headers,
};
use betterlite_core::api::video_remix_list_transport::records as remix;
use betterlite_core::api::video_router_calls::types::VideoUpload;
use betterlite_core::api::video_selection::{
    VideoConfigTag, error::VideoSelectionError, get_provider_video_config,
};
use betterlite_core::api::videos_http_transport::video_config::{
    Headers, Params, RequestFiles, VideoEnvironment, VideoHttpConfig, VideoLogging, VideoReply,
    VideoRequestContext, request_file,
};
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_models::decisions::Json;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::error::ProviderError;
use betterlite_openai::hosted_vllm_media::videos::HostedVllmVideoError;
use betterlite_openai::openai_video_identifiers::multipart::MediaBody;
use betterlite_openai::videos::config::{VideoCredentials, complete_url, validate_environment};
use betterlite_openai::videos::content::content_request;
use betterlite_openai::videos::create::{
    CreateVideoForm, VideoCreate, create_request, create_response,
};
use betterlite_openai::videos::error::{VideoError, get_error_class};
use secrecy::{ExposeSecret as _, SecretString};
use std::collections::BTreeMap;
use std::io::Error as IoError;
use thiserror::Error;

#[derive(Clone)]
pub(super) struct OpenAi {
    pub(super) client: ProxiedClient,
    pub(super) key: Option<SecretString>,
    // the create route's input_reference buffer, which OpenAI's map_openai_params leaves out of the options
    pub(super) upload: Option<VideoUpload>,
}

#[derive(Debug, Error)]
pub(super) enum Failure {
    #[error(transparent)]
    Video(#[from] VideoError),
    #[error(transparent)]
    Shape(#[from] ResponseRewriteError),
    #[error("the route does not support this video operation")]
    Operation,
    #[error("the video reference could not be read: {0}")]
    Io(#[from] IoError),
    #[error(transparent)]
    Hosted(#[from] HostedVllmVideoError),
}

impl From<Failure> for ConfigFailure {
    fn from(error: Failure) -> Self {
        Self {
            source: Box::new(error),
        }
    }
}

impl OpenAi {
    pub(super) fn headers(
        &self,
        api_key: Option<&SecretString>,
        params: Option<&Params>,
    ) -> Headers {
        let credentials = VideoCredentials {
            api_key: api_key.cloned(),
            params_api_key: params_api_key(params),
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

// litellm_params.api_key, which a video config reads before the key it was handed
pub(super) fn params_api_key(params: Option<&Params>) -> Option<SecretString> {
    params
        .and_then(|values| values.get("api_key"))
        .and_then(|value| {
            if let Json::Text(text) = value {
                Some(SecretString::from(text.clone()))
            } else {
                None
            }
        })
}

// batch_to_bytesio hands over a nameless buffer, so the part keeps B525's input_reference.png
pub(super) fn form_parts(
    form: CreateVideoForm<'_>,
) -> Result<(Params, RequestFiles, String), Failure> {
    let mut files = RequestFiles::new();
    for part in form.files {
        files.push(request_file(part, None)?);
    }
    Ok((transcode(&form.fields)?, files, form.api_base))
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
        matches!(tag, VideoConfigTag::OpenAi).then_some(self)
    }
}

// Both transports require the same OpenAI setup with distinct environment and error types.
macro_rules! openai_environment {
    ($environment:ty, $error:ty) => {
        fn validate_environment(&self, request: $environment) -> Headers {
            self.headers(request.api_key, request.litellm_params)
        }

        fn get_complete_url(
            &self,
            _model: &str,
            api_base: Option<&str>,
            _litellm_params: &Params,
        ) -> Result<String, $error> {
            Ok(complete_url(api_base))
        }
    };
}

impl VideoHttpConfig for OpenAi {
    type Error = Failure;

    openai_environment!(VideoEnvironment<'_>, Failure);

    fn use_multipart_form_data(&self) -> bool {
        true
    }

    fn transform_video_create_request(
        &self,
        model: &str,
        prompt: &str,
        optional_params: &Params,
        context: VideoRequestContext<'_>,
    ) -> Result<(Params, RequestFiles, String), Failure> {
        let options: VideoCreate = transcode(optional_params)?;
        let media = self
            .upload
            .as_ref()
            .map(|upload| MediaBody::Bytes(upload.bytes.as_slice()));
        form_parts(create_request(
            model,
            prompt,
            context.api_base,
            &options,
            media,
        ))
    }

    // ast-grep-ignore: no-long-names
    fn transform_video_create_response(
        &self,
        model: &str,
        reply: VideoReply<'_>,
        _request_data: Option<&Params>,
    ) -> Result<VideoObject, Failure> {
        let video = create_response(model, &reply.raw_response.body, reply.custom_llm_provider)?;
        Ok(transcode(&video)?)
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
    openai_environment!(remix::VideoEnvironment<'_>, ConfigFailure);

    fn transform_video_remix_request(
        &self,
        video_id: &str,
        prompt: &str,
        extra_body: Option<&remix::Params>,
        context: remix::VideoRequestContext<'_>,
    ) -> Result<RequestParts, ConfigFailure> {
        openai_remix::transformed(video_id, prompt, extra_body, context)
    }

    fn transform_video_remix_response(
        &self,
        reply: remix::VideoReply<'_>,
    ) -> Result<VideoObject, ConfigFailure> {
        openai_remix::converted(&reply)
    }

    fn transform_video_list_request(
        &self,
        query: remix::VideoListQuery<'_>,
        context: remix::VideoRequestContext<'_>,
    ) -> Result<RequestParts, ConfigFailure> {
        openai_list::transformed(query, context)
    }

    fn transform_video_list_response(
        &self,
        reply: remix::VideoReply<'_>,
    ) -> Result<Params, ConfigFailure> {
        openai_list::converted(&reply)
    }

    fn get_error_class(
        &self,
        message: &str,
        status_code: u16,
        headers: ErrorHeaders,
    ) -> ProviderError {
        get_error_class(message, status_code, text_headers(headers))
    }
}
