use std::io;

use betterlite_core::api::response_id_traversal::response_id::{ResponseRewriteError, transcode};
use betterlite_core::api::video_generation_call::providers::{
    VideoGenerationConfig, openai_video_params,
};
use betterlite_core::api::video_records::VideoObject;
// ast-grep-ignore: no-long-names
use betterlite_core::api::video_records::VideoCreateOptionalRequestParams as CreateParams;
use betterlite_core::api::video_status_transport::error::{ProviderFailure, check_response};
use betterlite_core::api::videos_http_transport::video_config::{
    ErrorFacts, Headers, Params, RequestFiles, VideoEnvironment, VideoHttpConfig, VideoLogging,
    VideoReply, VideoRequestContext,
};
use betterlite_http::proxy::UpstreamResponse;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_video_identifiers::multipart::MediaBody;
use betterlite_openai::videos::config::complete_url;
use betterlite_openai::videos::content::content_request;
use betterlite_openai::videos::create::{create_request, create_response};
use betterlite_openai::videos::error::VideoError;

use super::{Provider, media};

#[derive(Debug, thiserror::Error)]
pub(crate) enum TransformError {
    #[error(transparent)]
    Video(#[from] VideoError),
    #[error(transparent)]
    Media(#[from] io::Error),
    #[error(transparent)]
    Conversion(#[from] ResponseRewriteError),
    #[error(transparent)]
    Http(#[from] ProviderFailure),
}

impl VideoGenerationConfig for Provider<'_> {
    fn map_openai_params(
        &self,
        options: &CreateParams,
        _model: &str,
        _drop_params: bool,
    ) -> Params {
        let mut params = openai_video_params(options);
        // Binary references already travel with the upload, but text has to cross the parameter map.
        if let Some(MediaBody::Text(reference)) = options.input_reference.as_ref().map(media) {
            params.insert(
                "input_reference".to_owned(),
                Json::Text(reference.to_owned()),
            );
        }
        params
    }
}

impl VideoHttpConfig for Provider<'_> {
    type Error = TransformError;

    environment!(TransformError);

    fn use_multipart_form_data(&self) -> bool {
        true
    }

    fn transform_video_create_request(
        &self,
        model: &str,
        prompt: &str,
        options: &Params,
        context: VideoRequestContext<'_>,
    ) -> Result<(Params, RequestFiles, String), TransformError> {
        let reference = if let Some(Json::Text(text)) = options.get("input_reference") {
            Some(MediaBody::Text(text))
        } else {
            self.upload
                .as_ref()
                .map(|upload| MediaBody::Bytes(&upload.bytes))
        };
        let form = create_request(
            model,
            prompt,
            context.api_base,
            &transcode(options)?,
            reference,
        );
        let files = form
            .files
            .into_iter()
            .map(|part| self.file(part))
            .collect::<io::Result<_>>()?;
        Ok((transcode(&form.fields)?, files, form.api_base))
    }

    // ast-grep-ignore: no-long-names
    fn transform_video_create_response(
        &self,
        model: &str,
        reply: VideoReply<'_>,
        _data: Option<&Params>,
    ) -> Result<VideoObject, TransformError> {
        let object = create_response(model, &reply.raw_response.body, reply.custom_llm_provider)?;
        Ok(transcode(&object)?)
    }

    // ast-grep-ignore: no-long-names
    fn transform_video_content_request(
        &self,
        id: &str,
        variant: Option<&str>,
        context: VideoRequestContext<'_>,
    ) -> Result<(String, Params), TransformError> {
        let (url, query) = content_request(id, context.api_base, variant)?;
        Ok((url, transcode(&query)?))
    }

    // ast-grep-ignore: no-long-names
    fn transform_video_content_response(
        &self,
        reply: &UpstreamResponse,
        _log: &mut VideoLogging,
    ) -> Result<Vec<u8>, TransformError> {
        check_response(reply)?;
        Ok(reply.body.clone())
    }

    fn error_facts(&self, error: &TransformError) -> ErrorFacts {
        let mut facts = ErrorFacts {
            message: error.to_string(),
            status_code: None,
            headers: Headers::new(),
        };
        if let TransformError::Http(failure) = error {
            facts.status_code = failure.status_code;
            facts.headers = failure.headers.clone().unwrap_or_default();
        }
        facts
    }
}
