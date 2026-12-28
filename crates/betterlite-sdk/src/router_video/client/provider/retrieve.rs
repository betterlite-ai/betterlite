use super::super::pool::{NoBlocking, StatusClient};
use super::{Provider, transcode};
use async_trait::async_trait;
use betterlite_core::api::video_records::VideoObject;
use betterlite_core::api::video_remix_list_transport::config::VideoRemixListConfig;
use betterlite_core::api::video_remix_list_transport::error::{ConfigFailure, ErrorHeaders};
use betterlite_core::api::video_remix_list_transport::openai::{list, remix, text_headers};
use betterlite_core::api::video_remix_list_transport::records::{
    Headers, Params, VideoEnvironment, VideoListQuery, VideoReply, VideoRequestContext,
};
use betterlite_core::api::video_status_transport::config::{VideoErrorClasses, VideoStatusConfig};
use betterlite_core::api::video_status_transport::error::{
    BaseLlmException, ProviderFailure, provider_failure,
};
use betterlite_core::api::video_status_transport::openai::{error_class, retrieve_object};
use betterlite_core::api::video_status_transport::records::{
    VideoEnvironment as StatusEnv, VideoReply as StatusReply, VideoRequestContext as StatusContext,
};
use betterlite_openai::error::ProviderError;
use betterlite_openai::videos::config::complete_url;
use betterlite_openai::videos::error::get_error_class;
use betterlite_openai::videos::segment::path_url;
use betterlite_openai::videos::status::status_response;
use http::header::{HeaderName, HeaderValue};

impl VideoRemixListConfig for Provider<'_> {
    environment!(ConfigFailure);
    fn transform_video_remix_request(
        &self,
        id: &str,
        prompt: &str,
        body: Option<&Params>,
        context: VideoRequestContext<'_>,
    ) -> Result<(String, Params), ConfigFailure> {
        remix::transformed(id, prompt, body, context)
    }

    fn transform_video_remix_response(
        &self,
        response: VideoReply<'_>,
    ) -> Result<VideoObject, ConfigFailure> {
        remix::converted(&response)
    }

    fn transform_video_list_request(
        &self,
        query: VideoListQuery<'_>,
        context: VideoRequestContext<'_>,
    ) -> Result<(String, Params), ConfigFailure> {
        list::transformed(query, context)
    }

    fn transform_video_list_response(
        &self,
        response: VideoReply<'_>,
    ) -> Result<Params, ConfigFailure> {
        list::converted(&response)
    }

    fn get_error_class(&self, message: &str, status: u16, headers: ErrorHeaders) -> ProviderError {
        get_error_class(message, status, text_headers(headers))
    }
}

impl VideoErrorClasses for Provider<'_> {
    fn get_error_class(&self, message: &str, status: u16, headers: &Headers) -> BaseLlmException {
        error_class(message, status, headers)
    }
}

#[async_trait]
impl VideoStatusConfig for Provider<'_> {
    type SyncClient = NoBlocking;
    type AsyncClient = StatusClient;
    fn validate_environment(&self, env: StatusEnv<'_>) -> Result<Headers, ProviderFailure> {
        for (name, value) in env.headers {
            HeaderName::from_bytes(name.as_bytes()).map_err(provider_failure)?;
            HeaderValue::from_str(value).map_err(provider_failure)?;
        }
        Ok(self.headers(env.headers, env.api_key, env.litellm_params))
    }
    base_url!(get_complete_url, ProviderFailure);

    // ast-grep-ignore: no-long-names
    fn transform_video_status_retrieve_request(
        &self,
        id: &str,
        context: StatusContext<'_>,
    ) -> Result<(String, Params), ProviderFailure> {
        path_url(id, context.api_base, "")
            .map(|url| (url, Params::new()))
            .map_err(provider_failure)
    }

    // ast-grep-ignore: no-long-names
    fn transform_video_status_retrieve_response(
        &self,
        response: StatusReply<'_>,
        _client: Option<&NoBlocking>,
    ) -> Result<VideoObject, ProviderFailure> {
        retrieve_object(&response)
    }

    // ast-grep-ignore: no-long-names
    async fn async_transform_video_status_retrieve_response(
        &self,
        response: StatusReply<'_>,
        _client: Option<&StatusClient>,
    ) -> Result<VideoObject, ProviderFailure> {
        if !self.sdk.python_router {
            return retrieve_object(&response);
        }
        let video = status_response(&response.raw_response.body, response.custom_llm_provider)
            .map_err(provider_failure)?;
        transcode(&video).map_err(provider_failure)
    }
}
