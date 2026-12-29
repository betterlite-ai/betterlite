use std::collections::BTreeMap;

use super::queue::{Eden, Queue};
use betterlite_core::api::bfl::edit::media::SuppliedMedia;
use betterlite_core::api::fal::video_results::content::joined_headers;
use betterlite_core::api::fal::video_results::error::VideoResultsError;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::api::runway::video_lifecycle::error::VideoLifecycleError;
use betterlite_core::api::video_generation_call::providers::{
    VideoGenerationConfig, VideoGenerationProviders, openai_video_params,
};
use betterlite_models::decisions::Json;
use betterlite_openai::edenai_videos::{self, EdenAiVideoError};
// ast-grep-ignore: no-long-names
use betterlite_core::api::video_records::{VideoCreateOptionalRequestParams, VideoObject};
use betterlite_core::api::video_selection::VideoConfigTag;
use betterlite_core::api::videos_http_transport::client::{
    ClientError, ClientRequest, ClientSource,
};
use betterlite_core::api::videos_http_transport::video_config::{
    ErrorFacts, Headers, Params, RequestFiles, VideoEnvironment, VideoHttpConfig, VideoLogging,
    VideoReply, VideoRequestContext,
};
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_openai::hosted_vllm_media::videos::{self, VideoFormRequest};
use betterlite_openai::openai_video_identifiers::multipart::MediaBody;
use betterlite_openai::videos::create::VideoCreate;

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
    Eden(Eden),
    Queued(Queue),
}

pub(super) struct Creators {
    pub(super) fal: Creator,
    pub(super) runway: Creator,
    pub(super) openai: Creator,
    pub(super) hosted: Creator,
    pub(super) eden: Option<Creator>,
}

impl VideoGenerationProviders for Creators {
    type Config = Creator;
    type Source = Creator;

    fn video_config(&self, tag: &VideoConfigTag) -> Option<(&Creator, &Creator)> {
        match tag {
            VideoConfigTag::OpenAi => Some((&self.openai, &self.openai)),
            VideoConfigTag::HostedVllm(_) => Some((&self.hosted, &self.hosted)),
            VideoConfigTag::RunwayMl => Some((&self.runway, &self.runway)),
            VideoConfigTag::FalAi => Some((&self.fal, &self.fal)),
            VideoConfigTag::EdenAi => self.eden.as_ref().map(|config| (config, config)),
            VideoConfigTag::Azure | VideoConfigTag::Gemini | VideoConfigTag::VertexAi => None,
        }
    }
}

impl Creator {
    // Queued providers need an asynchronous artifact fetch before they can return bytes.
    fn direct_content(
        &self,
        response: &UpstreamResponse,
        logging: &mut VideoLogging,
    ) -> Result<Vec<u8>, Failure> {
        match self {
            Self::OpenAi(openai) | Self::Hosted(HostedVllm { openai, .. }) => {
                openai.transform_video_content_response(response, logging)
            }
            Self::Eden(_) => Ok(edenai_videos::content_response(
                response.status,
                &response.body,
                &joined_headers(&response.headers),
            )?),
            Self::Queued(_) => Err(Failure::Operation),
        }
    }

    const fn openai(&self) -> &OpenAi {
        match self {
            Self::OpenAi(openai) => openai,
            Self::Hosted(hosted) => &hosted.openai,
            Self::Eden(eden) => &eden.openai,
            Self::Queued(queue) => &queue.openai,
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
        let media = self
            .openai
            .upload
            .as_ref()
            .map(|upload| MediaBody::Bytes(upload.bytes.as_slice()));
        let request = VideoFormRequest {
            params: optional_params,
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
        let mut params = openai_video_params(options);
        if matches!(self, Self::Queued(_) | Self::Eden(_))
            && let Some(SuppliedMedia::Text(text)) = &options.input_reference
        {
            params.insert("input_reference".to_owned(), Json::Text(text.clone()));
        }
        params
    }
}

impl VideoHttpConfig for Creator {
    type Error = Failure;

    fn validate_environment(&self, request: VideoEnvironment<'_>) -> Headers {
        match self {
            Self::OpenAi(openai) => openai.validate_environment(request),
            Self::Eden(eden) => eden.headers(request).unwrap_or_default(),
            Self::Queued(queue) => queue.headers(request.headers).unwrap_or_default(),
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
            Self::Queued(queue) => queue.base(api_base),
            Self::Eden(eden) => eden.url(model, api_base, litellm_params),
            Self::OpenAi(openai) => openai.get_complete_url(model, api_base, litellm_params),
            Self::Hosted(hosted) => {
                videos::get_complete_url(api_base, &hosted.environment).map_err(Failure::Hosted)
            }
        }
    }

    fn use_multipart_form_data(&self) -> bool {
        matches!(self, Self::OpenAi(_) | Self::Hosted(_))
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
            Self::Queued(queue) => queue.create(model, prompt, optional_params, context.api_base),
            Self::Eden(eden) => {
                let options: VideoCreate = transcode(optional_params)?;
                let upload = eden.openai.upload.as_ref();
                let media = upload.map(|file| MediaBody::Bytes(&file.bytes));
                let form =
                    edenai_videos::create_request(model, prompt, context.api_base, &options, media);
                form_parts(&form.fields, form.files, form.api_base)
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
        if let Self::Queued(queue) = self {
            return queue.created(model, &reply, request_data);
        }
        if let Self::Eden(_) = self {
            return Eden::created(model, &reply);
        }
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
        if let Self::Queued(queue) = self {
            let url = queue.content_url(video_id, variant, context.api_base)?;
            return Ok((url, Params::new()));
        }
        self.openai()
            .transform_video_content_request(video_id, variant, context)
    }

    // ast-grep-ignore: no-long-names
    fn transform_video_content_response(
        &self,
        raw_response: &UpstreamResponse,
        logging_obj: &mut VideoLogging,
    ) -> Result<Vec<u8>, Failure> {
        self.direct_content(raw_response, logging_obj)
    }
    // ast-grep-ignore: no-long-names
    async fn async_transform_video_content_response(
        &self,
        raw_response: &UpstreamResponse,
        logging_obj: &mut VideoLogging,
    ) -> Result<Vec<u8>, Failure> {
        let Self::Queued(queue) = self else {
            return self.direct_content(raw_response, logging_obj);
        };
        queue.download(raw_response).await
    }
    fn error_facts(&self, error: &Failure) -> ErrorFacts {
        let mut facts = self.openai().error_facts(error);
        if let Failure::Eden(EdenAiVideoError::EdenAi(reply)) = error {
            facts.status_code = Some(reply.status_code);
            facts.headers.extend(reply.headers.clone());
        }
        if let Failure::Eden(EdenAiVideoError::MissingKey(missing)) = error {
            facts.status_code = Some(missing.status_code);
        }
        if let Failure::Result(VideoResultsError::Upstream(reply)) = error {
            facts.status_code = Some(reply.status_code);
            facts.headers.extend(reply.headers.clone());
        }
        if let Failure::Result(VideoResultsError::ArtifactStatus {
            status,
            headers,
            text,
        }) = error
        {
            facts.status_code = Some(*status);
            facts.headers.extend(headers.clone());
            facts.message.clone_from(text);
        }
        let Failure::Lifecycle(VideoLifecycleError::ArtifactStatus(reply)) = error else {
            return facts;
        };
        facts.status_code = Some(reply.status_code);
        for (name, value) in &reply.headers {
            if let Json::Text(text) = value {
                facts.headers.insert(name.clone(), text.clone());
            }
        }
        facts
    }
}
