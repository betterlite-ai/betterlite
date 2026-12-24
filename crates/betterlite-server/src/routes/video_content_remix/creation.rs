use std::collections::BTreeMap;

use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::api::video_generation_call::providers::{
    VideoGenerationConfig, VideoGenerationProviders, openai_video_params,
};
// ast-grep-ignore: no-long-names
use betterlite_core::api::video_records::{VideoCreateOptionalRequestParams, VideoObject};
use betterlite_core::api::video_selection::VideoConfigTag;
use betterlite_core::api::videos_http_transport::client::{
    ClientError, ClientRequest, ClientSource,
};
use betterlite_core::api::videos_http_transport::video_config::{
    Headers, Params, RequestFiles, VideoEnvironment, VideoHttpConfig, VideoLogging, VideoReply,
    VideoRequestContext,
};
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_openai::hosted_vllm_media::videos::{self, VideoFormRequest};
use betterlite_openai::openai_video_identifiers::multipart::MediaBody;
use indexmap::IndexMap;
use serde_json::Value;

use super::openai::{Failure, OpenAi, form_parts, params_api_key};

// HostedVLLMVideoConfig extends OpenAIVideoConfig, so the hosted config keeps the OpenAI one for what it inherits
#[derive(Clone)]
pub(super) struct HostedVllm {
    pub(super) openai: OpenAi,
    pub(super) environment: BTreeMap<String, String>,
    // the admin allowlist a media reference URL is checked against
    pub(super) allowed_hosts: Vec<String>,
}

// the create call's config for the tag B3332's selector answers
pub(super) enum Creator {
    OpenAi(OpenAi),
    Hosted(HostedVllm),
}

pub(super) struct Creators {
    pub(super) openai: Creator,
    pub(super) hosted: Creator,
}

impl VideoGenerationProviders for Creators {
    type Config = Creator;
    type Source = Creator;

    fn video_config(&self, tag: &VideoConfigTag) -> Option<(&Creator, &Creator)> {
        match tag {
            VideoConfigTag::OpenAi => Some((&self.openai, &self.openai)),
            VideoConfigTag::HostedVllm(_) => Some((&self.hosted, &self.hosted)),
            VideoConfigTag::Azure
            | VideoConfigTag::Gemini
            | VideoConfigTag::VertexAi
            | VideoConfigTag::RunwayMl
            | VideoConfigTag::FalAi => None,
        }
    }
}

impl Creator {
    const fn openai(&self) -> &OpenAi {
        match self {
            Self::OpenAi(openai) => openai,
            Self::Hosted(hosted) => &hosted.openai,
        }
    }
}

impl HostedVllm {
    fn create_request(
        &self,
        model: &str,
        prompt: &str,
        optional_params: &Params,
        context: VideoRequestContext<'_>,
    ) -> Result<(Params, RequestFiles, String), Failure> {
        let params: IndexMap<String, Value> = transcode(optional_params)?;
        let media = self
            .openai
            .upload
            .as_ref()
            .map(|upload| MediaBody::Bytes(upload.bytes.as_slice()));
        let request = VideoFormRequest {
            params: &params,
            allowed_hosts: &self.allowed_hosts,
        };
        let form = videos::transform_video_create_request(
            model,
            prompt,
            context.api_base,
            request,
            media,
        )?;
        form_parts(&form.fields, form.files, form.api_base)
    }
}

impl ClientSource for Creator {
    type Client = ProxiedClient;

    fn client(&self, request: ClientRequest<'_>) -> Result<ProxiedClient, ClientError> {
        self.openai().client(request)
    }
}

impl VideoGenerationConfig for Creator {
    // HostedVLLMVideoConfig drops the nulls OpenAIVideoConfig keeps, and the options hold none by this point
    fn map_openai_params(
        &self,
        // ast-grep-ignore: no-long-names
        options: &VideoCreateOptionalRequestParams,
        _model: &str,
        _drop_params: bool,
    ) -> Params {
        openai_video_params(options)
    }
}

impl VideoHttpConfig for Creator {
    type Error = Failure;

    fn validate_environment(&self, request: VideoEnvironment<'_>) -> Headers {
        match self {
            Self::OpenAi(openai) => openai.validate_environment(request),
            // the hosted config sets Authorization over the headers it was handed
            Self::Hosted(hosted) => videos::validate_environment(
                request.headers.clone().into_iter().collect(),
                request.api_key,
                params_api_key(request.litellm_params).as_ref(),
                &hosted.environment,
            )
            .into_iter()
            .collect(),
        }
    }

    fn get_complete_url(
        &self,
        model: &str,
        api_base: Option<&str>,
        litellm_params: &Params,
    ) -> Result<String, Failure> {
        match self {
            Self::OpenAi(openai) => openai.get_complete_url(model, api_base, litellm_params),
            Self::Hosted(hosted) => {
                videos::get_complete_url(api_base, &hosted.environment).map_err(Failure::Hosted)
            }
        }
    }

    fn use_multipart_form_data(&self) -> bool {
        self.openai().use_multipart_form_data()
    }

    fn transform_video_create_request(
        &self,
        model: &str,
        prompt: &str,
        optional_params: &Params,
        context: VideoRequestContext<'_>,
    ) -> Result<(Params, RequestFiles, String), Failure> {
        match self {
            Self::OpenAi(openai) => {
                openai.transform_video_create_request(model, prompt, optional_params, context)
            }
            Self::Hosted(hosted) => hosted.create_request(model, prompt, optional_params, context),
        }
    }

    // ast-grep-ignore: no-long-names
    fn transform_video_create_response(
        &self,
        model: &str,
        reply: VideoReply<'_>,
        request_data: Option<&Params>,
    ) -> Result<VideoObject, Failure> {
        self.openai()
            .transform_video_create_response(model, reply, request_data)
    }

    // ast-grep-ignore: no-long-names
    fn transform_video_content_request(
        &self,
        video_id: &str,
        variant: Option<&str>,
        context: VideoRequestContext<'_>,
    ) -> Result<(String, Params), Failure> {
        self.openai()
            .transform_video_content_request(video_id, variant, context)
    }

    // ast-grep-ignore: no-long-names
    fn transform_video_content_response(
        &self,
        raw_response: &UpstreamResponse,
        logging_obj: &mut VideoLogging,
    ) -> Result<Vec<u8>, Failure> {
        self.openai()
            .transform_video_content_response(raw_response, logging_obj)
    }
}
