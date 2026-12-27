use betterlite_core::api::video_content_call::handler::{
    ContentHandlerEnvironment, ContentHandlerRequest, VideoContentHandler,
};
use betterlite_core::api::video_content_call::{PendingContent, error::transport_parts};
use betterlite_core::api::videos_http_transport::client::{ClientSource, VideoDeps};
use betterlite_core::api::videos_http_transport::content::{
    VideoContentCall, video_content_handler,
};
use betterlite_core::api::videos_http_transport::video_config::VideoHttpConfig;
pub(super) struct ProviderHeadersHandler;
impl<Config, Source> VideoContentHandler<Config, Source> for ProviderHeadersHandler
where
    Config: VideoHttpConfig,
    Source: ClientSource,
{
    fn handle<'call>(
        &'call self,
        environment: ContentHandlerEnvironment<'call, Config, Source>,
        request: ContentHandlerRequest<'call, Source::Client>,
        is_async: bool,
    ) -> PendingContent<'call> {
        let config = environment.config;
        let source = environment.source;
        let logging = environment.logging;
        let redactor = environment.redactor;
        Box::pin(async move {
            let deps = VideoDeps {
                config,
                source,
                supplied: request.client,
            };
            let call = VideoContentCall {
                video_id: &request.video_id,
                custom_llm_provider: &request.custom_llm_provider,
                litellm_params: &request.litellm_params,
                extra_headers: request.extra_headers.as_ref(),
                api_key: None,
                variant: request.variant.as_deref(),
                timeout: request.timeout,
            };
            video_content_handler(&deps, &call, logging, is_async)
                .await
                .map_err(|error| {
                    transport_parts(&error, &request.custom_llm_provider, config, redactor)
                        .into_mapped_with_headers()
                })
        })
    }
}
mod tests;
