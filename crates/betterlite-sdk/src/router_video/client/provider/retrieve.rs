use super::super::pool::{NoBlocking, StatusClient};
use super::{Provider, transcode};
use async_trait::async_trait;
use betterlite_core::api::video_records::VideoObject;
use betterlite_core::api::video_remix_list_transport::{
    config::VideoRemixListConfig,
    error::{ConfigFailure as Failure, ErrorHeaders},
    openai::{config_failure, list, remix, text_headers},
    records::{
        Headers, Params, VideoEnvironment, VideoListQuery, VideoReply as Reply, VideoRequestContext,
    },
};
use betterlite_core::api::video_status_transport::{
    config::{VideoErrorClasses, VideoStatusConfig},
    error::{BaseLlmException as Status, ProviderFailure, provider_failure},
    openai::{error_class, retrieve_object},
    records::{
        VideoEnvironment as StatusEnv, VideoReply as StatusReply,
        VideoRequestContext as StatusContext,
    },
};
use betterlite_openai::error::ProviderError as Error;
use betterlite_openai::videos::{config::complete_url, error::get_error_class};
use betterlite_openai::videos::{list::list_response, segment::path_url, status::status_response};
use http::header::{HeaderName, HeaderValue};

impl VideoRemixListConfig for Provider<'_> {
    environment!(Failure);
    fn transform_video_remix_request(
        &self,
        video_id: &str,
        prompt: &str,
        extra_body: Option<&Params>,
        context: VideoRequestContext<'_>,
    ) -> Result<(String, Params), Failure> {
        remix::transformed(video_id, prompt, extra_body, context)
    }
    fn transform_video_remix_response(&self, reply: Reply<'_>) -> Result<VideoObject, Failure> {
        remix::converted(&reply)
    }
    fn transform_video_list_request(
        &self,
        query: VideoListQuery<'_>,
        context: VideoRequestContext<'_>,
    ) -> Result<(String, Params), Failure> {
        list::transformed(query, context)
    }
    fn transform_video_list_response(&self, reply: Reply<'_>) -> Result<Params, Failure> {
        if self.sdk.python_router {
            return python_page(&reply.raw_response.body);
        }
        list::converted(&reply)
    }
    fn get_error_class(&self, message: &str, status_code: u16, headers: ErrorHeaders) -> Error {
        get_error_class(message, status_code, text_headers(headers))
    }
}

impl VideoErrorClasses for Provider<'_> {
    fn get_error_class(&self, error_message: &str, status_code: u16, headers: &Headers) -> Status {
        error_class(error_message, status_code, headers)
    }
}

#[async_trait]
impl VideoStatusConfig for Provider<'_> {
    type SyncClient = NoBlocking;
    type AsyncClient = StatusClient;
    fn validate_environment(&self, request: StatusEnv<'_>) -> Result<Headers, ProviderFailure> {
        for (name, value) in request.headers {
            HeaderName::from_bytes(name.as_bytes()).map_err(provider_failure)?;
            HeaderValue::from_str(value).map_err(provider_failure)?;
        }
        Ok(self.headers(request.headers, request.api_key, request.litellm_params))
    }
    base_url!(get_complete_url, ProviderFailure);

    // ast-grep-ignore: no-long-names
    fn transform_video_status_retrieve_request(
        &self,
        video_id: &str,
        context: StatusContext<'_>,
    ) -> Result<(String, Params), ProviderFailure> {
        path_url(video_id, context.api_base, "")
            .map(|url| (url, Params::new()))
            .map_err(provider_failure)
    }
    // ast-grep-ignore: no-long-names
    fn transform_video_status_retrieve_response(
        &self,
        reply: StatusReply<'_>,
        _client: Option<&NoBlocking>,
    ) -> Result<VideoObject, ProviderFailure> {
        retrieve_object(&reply)
    }
    // ast-grep-ignore: no-long-names
    async fn async_transform_video_status_retrieve_response(
        &self,
        reply: StatusReply<'_>,
        _client: Option<&StatusClient>,
    ) -> Result<VideoObject, ProviderFailure> {
        if !self.sdk.python_router {
            return retrieve_object(&reply);
        }
        let video = status_response(&reply.raw_response.body, reply.custom_llm_provider)
            .map_err(provider_failure)?;
        transcode(&video).map_err(provider_failure)
    }
}

// Only a dictionary containing data goes through the OpenAI identifier transformation.
pub(in crate::router_video::client) fn python_page(body: &[u8]) -> Result<Params, Failure> {
    let fields: Params = serde_json::from_slice(body).map_err(config_failure)?;
    if !fields.contains_key("data") {
        return Ok(fields);
    }
    let page = list_response(body, Some("openai")).map_err(config_failure)?;
    transcode(&page).map_err(config_failure)
}
