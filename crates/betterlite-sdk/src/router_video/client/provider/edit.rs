use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::api::video_edit_transport::config::{
    BaseVideoConfig, Headers, Params, RequestFile, RequestFiles, VideoEditInput, VideoEnvironment,
    VideoExtensionInput, VideoReply, VideoRequestContext,
};
use betterlite_core::api::video_edit_transport::error::BoxError;
use betterlite_core::api::video_records::VideoObject;
use betterlite_openai::error::ProviderError;
use betterlite_openai::video_edits::edit::{VideoEditRequest, transform_video_edit_request};
// ast-grep-ignore: no-long-names
use betterlite_openai::video_edits::extension::transform_video_extension_request as extension;
use betterlite_openai::video_edits::extension::{VideoExtension, VideoExtensionRequest};
use betterlite_openai::video_edits::response::{VideoReply as Reply, transform_video_response};
use betterlite_openai::videos::config::complete_url;
use betterlite_openai::videos::error::get_error_class;

use super::Provider;
use std::io::Cursor;

macro_rules! edit_input {
    ($ty:ident, $input:ident, $context:ident, $($name:ident: $value:expr),+ $(,)?) => {
        $ty {
            prompt: $input.prompt.to_owned(),
            video_id: $input.video_id.to_owned(),
            api_base: $context.api_base.to_owned(),
            extra_body: $input.extra_body.cloned(),
            $($name: $value,)+
        }
    };
}

impl BaseVideoConfig for Provider<'_> {
    environment!(BoxError);

    fn get_video_edit_prefetch_params(
        &self,
        _id: &str,
        _context: VideoRequestContext<'_>,
    ) -> Option<(String, Params)> {
        None
    }

    fn transform_video_edit_request(
        &self,
        input: VideoEditInput<'_>,
        context: VideoRequestContext<'_>,
    ) -> Result<(String, Params, Option<RequestFiles>), BoxError> {
        let mut reader = Cursor::default();
        let form = transform_video_edit_request(edit_input!(VideoEditRequest, input, context,
            video_file: input.video_file.map(|value| self.video(value, &mut reader)),
            prefetched_source_data: None,
        ));
        let file = form.files.map(|part| self.file(part)).transpose()?;
        let files = file.map(|item| {
            vec![RequestFile {
                field: item.field,
                filename: item.filename,
                content: item.content,
                content_type: item.content_type,
            }]
        });
        Ok((form.url, form.body, files))
    }

    fn transform_video_edit_response(
        &self,
        response: VideoReply<'_>,
        _data: Option<&Params>,
    ) -> Result<VideoObject, BoxError> {
        let video = transform_video_response(&Reply {
            body: &response.raw_response.body,
            custom_llm_provider: response.custom_llm_provider,
            request_data: None,
        })?;
        Ok(transcode(&video)?)
    }

    // ast-grep-ignore: no-long-names
    fn transform_video_extension_request(
        &self,
        input: VideoExtensionInput<'_>,
        context: VideoRequestContext<'_>,
    ) -> Result<(String, Params), BoxError> {
        let VideoExtension { url, body } =
            extension(edit_input!(VideoExtensionRequest, input, context,
                seconds: input.seconds.to_owned(),
            ));
        Ok((url, body))
    }

    // ast-grep-ignore: no-long-names
    fn transform_video_extension_response(
        &self,
        response: VideoReply<'_>,
    ) -> Result<VideoObject, BoxError> {
        self.transform_video_edit_response(response, None)
    }

    fn get_error_class(&self, message: &str, status: u16, headers: &Headers) -> ProviderError {
        get_error_class(message, status, headers.clone().into_iter().collect())
    }
}
