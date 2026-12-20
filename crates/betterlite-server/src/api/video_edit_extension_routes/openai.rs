use super::sdk::Session;
use betterlite_core::api::bfl::edit::media::SuppliedMedia;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::api::video_edit_transport::config::{
    BaseVideoConfig, Headers, Params, RequestFile, RequestFiles, VideoEditInput, VideoEnvironment,
    VideoExtensionInput, VideoReply, VideoRequestContext,
};
use betterlite_core::api::video_edit_transport::error::{BoxError, FieldTypeError};
use betterlite_core::api::video_records::VideoObject;
use betterlite_openai::error::ProviderError;
use betterlite_openai::openai_video_identifiers::multipart::MediaBody;
use betterlite_openai::video_edits::edit::{VideoEditRequest, transform_video_edit_request};
use betterlite_openai::video_edits::extension::VideoExtensionRequest;
// ast-grep-ignore: no-long-names - B526 exports the provider transform by this name
use betterlite_openai::video_edits::extension::transform_video_extension_request as extend;
use betterlite_openai::video_edits::response::{VideoReply as Reply, transform_video_response};
use betterlite_openai::videos::config::{VideoCredentials, complete_url, validate_environment};
use betterlite_openai::videos::error::get_error_class;
use secrecy::ExposeSecret as _;
use std::collections::BTreeMap;
use std::io::Cursor;

impl BaseVideoConfig for Session {
    fn validate_environment(&self, request: VideoEnvironment<'_>) -> Headers {
        let settings = &self.server.config.sections.resource_sdk_settings;
        let credentials = VideoCredentials {
            api_key: request.api_key.cloned(),
            params_api_key: self.deployment.as_ref().and_then(|row| row.api_key.clone()),
            global_api_key: settings.api_key.clone(),
            openai_key: settings.openai_key.clone(),
            environment_api_key: settings.openai_api_key.clone(),
        };
        validate_environment(BTreeMap::new(), &credentials)
            .into_iter()
            .map(|(name, value)| (name, value.expose_secret().to_owned()))
            .collect()
    }
    fn get_complete_url(
        &self,
        _model: &str,
        _api_base: Option<&str>,
        _litellm_params: &Params,
    ) -> Result<String, BoxError> {
        let base = self
            .deployment
            .as_ref()
            .map(|row| row.api_base.as_str())
            .or(self
                .server
                .config
                .sections
                .resource_sdk_settings
                .api_base
                .as_deref());
        Ok(complete_url(base))
    }
    fn get_video_edit_prefetch_params(
        &self,
        _video_id: &str,
        _context: VideoRequestContext<'_>,
    ) -> Option<(String, Params)> {
        None
    }
    fn transform_video_edit_request(
        &self,
        input: VideoEditInput<'_>,
        context: VideoRequestContext<'_>,
    ) -> Result<(String, Params, Option<RequestFiles>), BoxError> {
        let bytes = match input.video_file {
            Some(SuppliedMedia::Bytes(content)) => Some(content),
            None => None,
            Some(SuppliedMedia::File(_) | SuppliedMedia::List(_) | SuppliedMedia::Text(_)) => {
                return Err(Box::new(FieldTypeError {
                    field: "video",
                    expected: "uploaded bytes",
                }));
            }
        };
        let mut reader = Cursor::new(bytes.map(Vec::as_slice).unwrap_or_default());
        let edit = transform_video_edit_request(VideoEditRequest {
            prompt: input.prompt.to_owned(),
            video_id: input.video_id.to_owned(),
            api_base: context.api_base.to_owned(),
            video_file: bytes.map(|_| MediaBody::Stream {
                name: self.filename.as_deref(),
                reader: &mut reader,
            }),
            extra_body: input.extra_body.cloned(),
            prefetched_source_data: None,
        });
        let files = edit.files.zip(bytes).map(|(file, content)| {
            vec![RequestFile {
                field: file.field,
                filename: Some(file.filename),
                content: content.clone(),
                content_type: Some(file.content_type.to_owned()),
            }]
        });
        Ok((edit.url, edit.body, files))
    }
    fn transform_video_edit_response(
        &self,
        reply: VideoReply<'_>,
        _request_data: Option<&Params>,
    ) -> Result<VideoObject, BoxError> {
        self.transform_video_extension_response(reply)
    }
    // ast-grep-ignore: no-long-names - the transport trait fixes this name
    fn transform_video_extension_request(
        &self,
        input: VideoExtensionInput<'_>,
        context: VideoRequestContext<'_>,
    ) -> Result<(String, Params), BoxError> {
        let result = extend(VideoExtensionRequest {
            prompt: input.prompt.to_owned(),
            video_id: input.video_id.to_owned(),
            seconds: input.seconds.to_owned(),
            api_base: context.api_base.to_owned(),
            extra_body: input.extra_body.cloned(),
        });
        Ok((result.url, result.body))
    }
    // ast-grep-ignore: no-long-names - the transport trait fixes this name
    fn transform_video_extension_response(
        &self,
        reply: VideoReply<'_>,
    ) -> Result<VideoObject, BoxError> {
        let object = transform_video_response(&Reply {
            body: &reply.raw_response.body,
            custom_llm_provider: reply.custom_llm_provider,
            request_data: None,
        })?;
        Ok(transcode(&object)?)
    }
    fn get_error_class(
        &self,
        error_message: &str,
        status_code: u16,
        headers: &Headers,
    ) -> ProviderError {
        get_error_class(
            error_message,
            status_code,
            headers
                .iter()
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
        )
    }
}
