use super::super::{openai::Failure, sdk::NoBlockingClient, status::PooledStatus};
use super::{Job, Queue, upstream};
use async_trait::async_trait;
use betterlite_core::api::fal::video_prepare::urls::job_urls;
use betterlite_core::api::fal::video_results::status::{
    StatusCall, StatusRequest, status_response,
};
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::api::runway::video_lifecycle::{
    LifecycleOperation, lifecycle_request, retrieve::retrieve_response,
};
use betterlite_core::api::video_records::VideoObject;
use betterlite_core::api::video_status_transport::config::{VideoErrorClasses, VideoStatusConfig};
use betterlite_core::api::video_status_transport::error::{
    BaseLlmException, ProviderFailure, provider_failure,
};
use betterlite_core::api::video_status_transport::openai::error_class;
use betterlite_core::api::video_status_transport::records::{
    Headers, Params, VideoEnvironment, VideoReply, VideoRequestContext,
};
use betterlite_http::client_kind::ClientKind;
use url::Url;
impl VideoErrorClasses for Queue {
    fn get_error_class(
        &self,
        error_message: &str,
        status_code: u16,
        headers: &Headers,
    ) -> BaseLlmException {
        error_class(error_message, status_code, headers)
    }
}
#[async_trait]
impl VideoStatusConfig for Queue {
    type SyncClient = NoBlockingClient;
    type AsyncClient = PooledStatus;
    fn validate_environment(
        &self,
        request: VideoEnvironment<'_>,
    ) -> Result<Headers, ProviderFailure> {
        self.headers(request.headers).map_err(provider_failure)
    }
    fn get_complete_url(
        &self,
        _model: &str,
        api_base: Option<&str>,
        _litellm_params: &Params,
    ) -> Result<String, ProviderFailure> {
        self.base(api_base).map_err(provider_failure)
    }
    // ast-grep-ignore: no-long-names
    fn transform_video_status_retrieve_request(
        &self,
        video_id: &str,
        context: VideoRequestContext<'_>,
    ) -> Result<(String, Params), ProviderFailure> {
        let base = context.api_base;
        let url = match &self.job {
            Job::Fal(probe) => {
                let url = job_urls(video_id, base).map_err(provider_failure)?.status;
                let request = StatusRequest {
                    url: Url::parse(&url).map_err(provider_failure)?,
                    headers: context.headers.clone().into_iter().collect(),
                };
                probe
                    .set(Box::new(request))
                    .map_err(|_used| provider_failure(Failure::Operation))?;
                url
            }
            Job::Runway => {
                lifecycle_request(LifecycleOperation::Status, video_id, Some(base))
                    .map_err(provider_failure)?
                    .url
            }
        };
        Ok((url, Params::new()))
    }
    // ast-grep-ignore: no-long-names
    fn transform_video_status_retrieve_response(
        &self,
        _reply: VideoReply<'_>,
        _client: Option<&NoBlockingClient>,
    ) -> Result<VideoObject, ProviderFailure> {
        Err(provider_failure(Failure::Operation))
    }
    // ast-grep-ignore: no-long-names
    async fn async_transform_video_status_retrieve_response(
        &self,
        reply: VideoReply<'_>,
        _client: Option<&PooledStatus>,
    ) -> Result<VideoObject, ProviderFailure> {
        let provider = reply.custom_llm_provider;
        let raw = reply.raw_response;
        let video = match &self.job {
            Job::Runway => retrieve_response(&raw.body, provider).map_err(provider_failure)?,
            Job::Fal(probe) => {
                let saved = probe
                    .get()
                    .ok_or_else(|| provider_failure(Failure::Operation))?;
                let request = StatusRequest {
                    url: saved.url.clone(),
                    headers: saved.headers.clone(),
                };
                let call = StatusCall {
                    request,
                    reply: &upstream(raw),
                    provider,
                };
                status_response(&self.clients(), ClientKind::Asynchronous, None, &call)
                    .await
                    .map_err(provider_failure)?
            }
        };
        transcode(&video).map_err(provider_failure)
    }
}
