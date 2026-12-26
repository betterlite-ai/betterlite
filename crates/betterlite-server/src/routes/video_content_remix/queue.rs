mod retrieve;
use std::collections::BTreeMap;
use std::sync::OnceLock;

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
    Headers, Params, RequestFiles, VideoReply,
};
use betterlite_http::client_kind::ClientKind;
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse, outbound::text_headers};
use betterlite_models::identity::provider_id::ProviderId;
use secrecy::SecretString;

use super::creation::{Creator, Creators, HostedVllm};
use super::openai::{Failure, OpenAi, params_api_key};

pub(super) enum Job {
    Fal(OnceLock<StatusRequest>),
    Runway,
}

pub(super) struct Queue {
    pub(super) openai: OpenAi,
    pub(super) job: Job,
    pub(super) auth: Result<BTreeMap<String, String>, String>,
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
        runway.api_key = key.clone();
        let version = api_version(&hosted.environment);
        let empty = BTreeMap::new();
        let queued = |job, auth| {
            Creator::Queued(Box::new(Queue {
                openai: hosted.openai.clone(),
                job,
                auth,
                now,
            }))
        };
        Self {
            fal: queued(
                Job::Fal(OnceLock::new()),
                fal.authorize(&empty, key.as_ref(), None)
                    .map_err(|error| error.to_string()),
            ),
            runway: queued(
                Job::Runway,
                credentials::validate_environment(&empty, &runway, &version)
                    .map_err(|error| error.to_string()),
            ),
            openai: Creator::OpenAi(hosted.openai.clone()),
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
        let auth = self
            .auth
            .as_ref()
            .map_err(|message| Failure::Queue(message.clone()))?;
        let mut headers = input.clone();
        headers.extend(auth.clone());
        Ok(headers)
    }

    pub(super) fn base(&self, base: Option<&str>) -> Result<String, Failure> {
        // The generation and content header hook is infallible. Reject absent credentials before building the outbound request.
        if let Err(message) = &self.auth {
            return Err(Failure::Queue(message.clone()));
        }
        Ok(match self.job {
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
        let (data, url) = match self.job {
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
        reply: VideoReply<'_>,
        data: Option<&Params>,
    ) -> Result<VideoObject, Failure> {
        let raw = reply.raw_response;
        let provider = reply.custom_llm_provider;
        let empty = Params::new();
        let request_data = data.unwrap_or(&empty);
        let video = match self.job {
            Job::Fal(_) => {
                let decoded = decode::decode_fal_video_reply(
                    raw.status,
                    &text_headers(&raw.headers),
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

    pub(super) fn content(
        &self,
        id: &str,
        variant: Option<&str>,
        base: &str,
    ) -> Result<(String, Params), Failure> {
        let url = match self.job {
            Job::Fal(_) => urls::job_urls(id, base)?.content,
            Job::Runway => {
                lifecycle_request(LifecycleOperation::Content { variant }, id, Some(base))?.url
            }
        };
        Ok((url, Params::new()))
    }

    pub(super) fn clients(&self) -> VideoClients<'_, ProxiedClient> {
        VideoClients {
            sync: &self.openai.client,
            asynchronous: &self.openai.client,
        }
    }

    pub(super) async fn download(&self, raw: &UpstreamResponse) -> Result<Vec<u8>, Failure> {
        let client = &self.openai.client;
        match self.job {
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
        headers: text_headers(&raw.headers),
        body: raw.body.clone(),
    }
}
