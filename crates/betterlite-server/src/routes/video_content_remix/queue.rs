mod retrieve;
use super::creation::{Creator, Creators, HostedVllm};
use super::openai::{AuthorizationError, Failure, OpenAi, form_parts, params_api_key};
use betterlite_config::types::Config;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::fal::video_prepare::{create, decode, params, settings, urls};
use betterlite_core::api::fal::video_results::{
    UpstreamReply, content, status::StatusRequest, transport::VideoClients,
};
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::api::runway::tasks::settings::api_version;
use betterlite_core::api::runway::video_create::{self, credentials, reply, request};
use betterlite_core::api::runway::video_lifecycle::{self, LifecycleOperation, lifecycle_request};
use betterlite_core::api::video_content_call::providers::{Selection, VideoContentProviders};
use betterlite_core::api::video_generation_call::providers::VideoGenerationProviders;
use betterlite_core::api::video_records::VideoObject;
use betterlite_core::api::video_selection::{
    VideoConfigTag, error::VideoSelectionError, get_provider_video_config,
};
use betterlite_core::api::videos_http_transport::video_config::{
    Headers, Params, RequestFiles, VideoEnvironment, VideoReply,
};
use betterlite_http::client_kind::ClientKind;
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::edenai_common::{EdenAiEnv, endpoint_url, require_api_key};
use betterlite_openai::edenai_videos::{self, EdenAiVideoError, PlanInput};
use betterlite_openai::openai_video_identifiers::multipart::MediaBody;
use betterlite_openai::videos::create::VideoCreate;
use betterlite_provider::gateway_provider_dispatch::context::DispatchSettings;
use secrecy::{ExposeSecret as _, SecretString};
use std::{collections::BTreeMap, sync::Arc};
use tokio::sync::OnceCell;
pub(super) enum Job {
    Fal(OnceCell<Box<StatusRequest>>),
    Runway,
}
pub(super) struct Queue {
    pub(super) openai: OpenAi,
    pub(super) job: Job,
    auth: Result<BTreeMap<String, String>, AuthorizationError>,
    pub(super) now: i64,
}
impl Creators {
    pub(super) fn for_call(hosted: HostedVllm, now: i64, params: &Params) -> Self {
        let key = params_api_key(Some(params));
        let fal = settings::FalVideoSettings {
            api_key: hosted
                .environment
                .get("FAL_AI_API_KEY")
                .cloned()
                .map(SecretString::from),
        };
        let mut runway = credentials::VideoCredentials::from_environment(&hosted.environment);
        runway.api_key.clone_from(&key);
        let version = api_version(&hosted.environment);
        let empty = BTreeMap::new();
        let queued = |job, auth| {
            Creator::Queued(Queue {
                openai: hosted.openai.clone(),
                job,
                auth,
                now,
            })
        };
        Self {
            fal: queued(
                Job::Fal(OnceCell::new()),
                fal.authorize(&empty, key.as_ref(), None)
                    .map_err(|error| AuthorizationError::Fal(Arc::new(error))),
            ),
            runway: queued(
                Job::Runway,
                credentials::validate_environment(&empty, &runway, &version)
                    .map_err(|error| AuthorizationError::Runway(Arc::new(error))),
            ),
            openai: Creator::OpenAi(hosted.openai.clone()),
            eden: None,
            hosted: Creator::Hosted(hosted),
        }
    }
}
impl VideoContentProviders for Creators {
    type Config = Creator;
    type Source = Creator;
    fn video_config(
        &self,
        provider: ProviderId,
    ) -> Result<Selection<'_, Self>, VideoSelectionError> {
        let Some(tag) = get_provider_video_config(None, provider)? else {
            return Ok(None);
        };
        if matches!(tag, VideoConfigTag::HostedVllm(_)) {
            return Ok(None);
        }
        Ok(VideoGenerationProviders::video_config(self, &tag))
    }
}
impl Queue {
    pub(super) fn headers(&self, input: &Headers) -> Result<Headers, Failure> {
        let auth = self.auth.as_ref().map_err(Clone::clone)?;
        let mut headers = input.clone();
        headers.extend(auth.clone());
        Ok(headers)
    }
    pub(super) fn base(&self, base: Option<&str>) -> Result<String, Failure> {
        self.auth.as_ref().map_err(Clone::clone)?;
        Ok(match &self.job {
            Job::Fal(_) => settings::complete_url(base),
            Job::Runway => base.unwrap_or(video_create::DEFAULT_API_BASE).to_owned(),
        })
    }
    pub(super) fn create(
        &self,
        model: &str,
        prompt: &str,
        options: &Params,
        base: &str,
    ) -> Result<(Params, RequestFiles, String), Failure> {
        let (data, url) = match &self.job {
            Job::Fal(_) => {
                let mapped = params::map_openai_params(options, model, false)?;
                create::create_request(model, prompt, base, &mapped)
            }
            Job::Runway => {
                let mapped = video_create::params::map_openai_params(options);
                let form = request::create_request(model, prompt, Some(base), &mapped);
                (form.body, form.url)
            }
        };
        Ok((data, Vec::new(), url))
    }
    pub(super) fn created(
        &self,
        model: &str,
        reply: &VideoReply<'_>,
        data: Option<&Params>,
    ) -> Result<VideoObject, Failure> {
        let raw = reply.raw_response;
        let provider = reply.custom_llm_provider;
        let empty = Params::new();
        let request_data = data.unwrap_or(&empty);
        let video = match &self.job {
            Job::Fal(_) => {
                let decoded = decode::decode_fal_video_reply(
                    raw.status,
                    &content::joined_headers(&raw.headers),
                    &raw.body,
                )?;
                create::create_response(&create::CreateResponseInput {
                    model,
                    reply: &decoded,
                    custom_llm_provider: provider,
                    request_data,
                    created_at: self.now,
                })?
            }
            Job::Runway => reply::create_response(model, &raw.body, provider, request_data)?,
        };
        Ok(transcode(&video)?)
    }
    pub(super) fn content_url(
        &self,
        id: &str,
        variant: Option<&str>,
        base: &str,
    ) -> Result<String, Failure> {
        if let Job::Fal(_) = &self.job {
            return Ok(urls::job_urls(id, base)?.content);
        }
        let request = lifecycle_request(LifecycleOperation::Content { variant }, id, Some(base))?;
        Ok(request.url)
    }
    pub(super) const fn clients(&self) -> VideoClients<'_, ProxiedClient> {
        VideoClients {
            sync: &self.openai.client,
            asynchronous: &self.openai.client,
        }
    }
    pub(super) async fn download(&self, raw: &UpstreamResponse) -> Result<Vec<u8>, Failure> {
        let client = &self.openai.client;
        match &self.job {
            Job::Fal(_) => Ok(content::content_response(
                &self.clients(),
                ClientKind::Asynchronous,
                &upstream(raw),
            )
            .await?),
            Job::Runway => Ok(video_lifecycle::content::content_response(
                &raw.body,
                client,
                ApiLimits::default(),
                client.limits.read_timeout,
            )
            .await?),
        }
    }
}
pub(super) fn upstream(raw: &UpstreamResponse) -> UpstreamReply {
    UpstreamReply {
        status: raw.status,
        headers: content::joined_headers(&raw.headers),
        body: raw.body.clone(),
    }
}

// The inherited video operations use the same upload and pooled client as the OpenAI transport.
pub(super) struct Eden {
    pub(super) openai: OpenAi,
    pub(super) env: EdenAiEnv,
}

impl Eden {
    pub(super) fn configured(openai: &OpenAi, config: &Config) -> Self {
        let settings = DispatchSettings::from(&config.sections.gateway_provider_keys);
        let mut env = EdenAiEnv::from(settings);
        let configured = &config.environment_variables;
        if let Some(key) = configured.get("EDENAI_API_KEY") {
            env.api_key.clone_from(key);
        }
        if let Some(base) = configured.get("EDENAI_API_BASE") {
            env.api_base = base.as_ref().map(|value| value.expose_secret().to_owned());
        }
        Self {
            openai: openai.clone(),
            env,
        }
    }

    pub(super) fn created(model: &str, reply: &VideoReply<'_>) -> Result<VideoObject, Failure> {
        let video = edenai_videos::create_response(
            model,
            &reply.raw_response.body,
            reply.custom_llm_provider,
        )?;
        Ok(transcode(&video)?)
    }

    pub(super) fn headers(
        &self,
        request: VideoEnvironment<'_>,
    ) -> Result<Headers, EdenAiVideoError> {
        let plan = edenai_videos::plan(&PlanInput {
            model: request.model,
            headers: &request.headers.clone().into_iter().collect(),
            api_key: request.api_key,
            litellm_params_api_key: params_api_key(request.litellm_params).as_ref(),
            api_base: None,
            env: &self.env,
        })?;
        Ok(plan.headers.into_iter().collect())
    }

    // The creation and list header traits are infallible. Reject missing credentials here before the send.
    pub(super) fn url(
        &self,
        model: &str,
        base: Option<&str>,
        params: &Params,
    ) -> Result<String, Failure> {
        let key = params_api_key(Some(params));
        require_api_key(key.as_ref(), model, &self.env).map_err(EdenAiVideoError::from)?;
        Ok(endpoint_url(base, "videos", &self.env))
    }

    pub(super) fn create(
        &self,
        model: &str,
        prompt: &str,
        params: &Params,
        base: &str,
    ) -> Result<(Params, RequestFiles, String), Failure> {
        let options: VideoCreate = transcode(params)?;
        let media = self
            .openai
            .upload
            .as_ref()
            .map(|file| MediaBody::Bytes(&file.bytes));
        let form = edenai_videos::create_request(model, prompt, base, &options, media);
        form_parts(&form.fields, form.files, form.api_base)
    }
}
