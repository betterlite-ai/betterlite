mod retrieve;
use super::creation::{Creator, Creators, HostedVllm};
use super::openai::{AuthorizationError, Failure, OpenAi, form_parts, params_api_key};
use super::sdk::rejected;
use super::{Calls, eden_failure};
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
use betterlite_core::api::video_router_calls::calls::VideoRouterError;
use betterlite_core::api::video_selection::{
    VideoConfigTag, error::VideoSelectionError, get_provider_video_config,
};
use betterlite_core::api::videos_http_transport::params as video_params;
use betterlite_core::api::videos_http_transport::video_config::{
    Headers, Params, RequestFiles, VideoEnvironment, VideoReply,
};
use betterlite_http::client_kind::ClientKind;
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_models::decisions::Json;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::edenai_common::{EdenAiEnv, PROVIDER, endpoint_url, require_api_key};
use betterlite_openai::edenai_videos::{self, EdenAiVideoError, PlanInput};
use betterlite_openai::openai_video_identifiers::ids::decode_video_id_with_provider;
use betterlite_openai::openai_video_identifiers::multipart::MediaBody;
use betterlite_provider::gateway_provider_dispatch::context::EdenLookup;
use secrecy::SecretString;
use std::{collections::BTreeMap, sync::Arc};
use tokio::sync::OnceCell;

type VideoUrl = Result<String, Failure>;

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
            eden: Creator::Eden(Eden {
                openai: hosted.openai.clone(),
                env: hosted.eden.env.clone(),
            }),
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
    pub(super) fn base(&self, base: Option<&str>) -> VideoUrl {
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
    pub(super) fn content_url(&self, id: &str, variant: Option<&str>, base: &str) -> VideoUrl {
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

#[derive(Clone)]
pub(super) struct Eden {
    pub(super) openai: OpenAi,
    pub(super) env: EdenAiEnv,
}

pub(super) fn eden_id(provider: Option<&str>, id: &str) -> bool {
    match provider {
        Some(name) => name == PROVIDER,
        None => {
            let decoded = decode_video_id_with_provider(id);
            decoded.custom_llm_provider.as_deref() == Some(PROVIDER)
        }
    }
}

impl Calls {
    pub(super) async fn eden(
        &self,
        selected: bool,
        params: &Params,
        key: Option<&SecretString>,
        mock: Option<&Json>,
    ) -> Result<Eden, VideoRouterError> {
        let env = if selected && matches!(mock, None | Some(Json::Null)) {
            let passed =
                video_params::api_key(key, params).map_err(|error| rejected(error.to_string()))?;
            let base =
                video_params::api_base(params).map_err(|error| rejected(error.to_string()))?;
            let settings = &self.state.config.sections.gateway_provider_keys;
            EdenLookup::Authenticated
                .environment(
                    &self.state.shared.live_secrets,
                    passed.as_ref(),
                    settings.api_key.as_ref(),
                    base,
                )
                .await
                .map_err(|error| eden_failure(&error))?
        } else {
            EdenAiEnv::default()
        };
        Ok(Eden {
            openai: self.caller.providers.clone(),
            env,
        })
    }
}

impl Eden {
    pub(super) fn video_form(
        &self,
        model: &str,
        prompt: &str,
        base: &str,
        params: &Params,
    ) -> Result<(Params, RequestFiles, String), Failure> {
        let options = transcode(params)?;
        let upload = self.openai.upload.as_ref();
        let media = upload.map(|clip| MediaBody::Bytes(&clip.bytes));
        let form = edenai_videos::create_request(model, prompt, base, &options, media);
        form_parts(&form.fields, form.files, form.api_base)
    }

    pub(super) fn created(model: &str, reply: &VideoReply<'_>) -> Result<VideoObject, Failure> {
        let body = &reply.raw_response.body;
        let video = edenai_videos::create_response(model, body, reply.custom_llm_provider)?;
        Ok(transcode(&video)?)
    }

    pub(super) fn headers(&self, call: VideoEnvironment<'_>) -> Result<Headers, EdenAiVideoError> {
        let plan = edenai_videos::plan(&PlanInput {
            model: call.model,
            headers: &call.headers.clone().into_iter().collect(),
            api_key: call.api_key,
            litellm_params_api_key: params_api_key(call.litellm_params).as_ref(),
            api_base: None,
            env: &self.env,
        })?;
        Ok(plan.headers.into_iter().collect())
    }

    // The creation and list header traits are infallible. Reject missing credentials here before the send.
    pub(super) fn url(&self, model: &str, base: Option<&str>, params: &Params) -> VideoUrl {
        let key = params_api_key(Some(params));
        require_api_key(key.as_ref(), model, &self.env).map_err(EdenAiVideoError::from)?;
        Ok(endpoint_url(base, "videos", &self.env))
    }
}
