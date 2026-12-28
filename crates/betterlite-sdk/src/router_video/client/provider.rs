use std::io::{self, Cursor};

use betterlite_core::api::bfl::edit::media::SuppliedMedia;
use betterlite_core::api::response_id_traversal::response_id::ResponseRewriteError;
use betterlite_core::api::video_content_call::providers::{Selection, VideoContentProviders};
use betterlite_core::api::video_edit_call::VideoEditConfigLookup;
use betterlite_core::api::video_edit_transport::config::BaseVideoConfig;
use betterlite_core::api::video_extension_call::VideoExtensionConfigLookup;
use betterlite_core::api::video_generation_call::providers::VideoGenerationProviders;
use betterlite_core::api::video_remix_call::config::VideoConfigLookup;
use betterlite_core::api::video_remix_list_transport::config::VideoRemixListConfig;
use betterlite_core::api::video_selection::error::VideoSelectionError;
use betterlite_core::api::video_selection::{VideoConfigTag, get_provider_video_config};
use betterlite_core::api::video_status_call::providers::VideoStatusProviders;
use betterlite_core::api::video_status_transport::config::StatusConfig;
use betterlite_core::api::videos_http_transport::video_config::{
    Headers, Params, RequestFile, request_file,
};
use betterlite_models::decisions::Json;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::openai_video_identifiers::multipart::{MediaBody, MultipartPart};
use betterlite_openai::video_edits::error::VideoEditError;
use betterlite_openai::videos::config::{VideoCredentials, validate_environment};
use betterlite_openai::videos::error::VideoError;
use secrecy::{ExposeSecret as _, SecretString};

use super::{Provider, Transport};

macro_rules! base_url {
    ($method:ident, $failure:ty) => {
        fn $method(&self, _: &str, base: Option<&str>, _: &Params) -> Result<String, $failure> {
            Ok(complete_url(base))
        }
    };
}

macro_rules! environment {
    ($failure:ty) => {
        fn validate_environment(&self, request: VideoEnvironment<'_>) -> Headers {
            self.headers(request.headers, request.api_key, request.litellm_params)
        }
        base_url!(get_complete_url, $failure);
    };
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum TransformError {
    #[error(transparent)]
    Video(#[from] VideoError),
    #[error("{message}")]
    Response { status: u16, message: String },
    #[error(transparent)]
    Media(#[from] io::Error),
    #[error(transparent)]
    Character(#[from] VideoEditError),
    #[error(transparent)]
    Conversion(#[from] ResponseRewriteError),
}

mod character;
mod edit;
mod generation;
mod retrieve;

impl Provider<'_> {
    fn credentials(&self, key: Option<&SecretString>, param: Option<&str>) -> VideoCredentials {
        let settings = self.settings;
        VideoCredentials {
            api_key: key.cloned(),
            params_api_key: param.map(|value| SecretString::from(value.to_owned())),
            global_api_key: settings.api_key.clone(),
            openai_key: settings.openai_key.clone(),
            environment_api_key: settings.openai_api_key.clone(),
        }
    }

    fn headers(
        &self,
        given: &Headers,
        key: Option<&SecretString>,
        params: Option<&Params>,
    ) -> Headers {
        let param = if let Some(Json::Text(text)) = params.and_then(|fields| fields.get("api_key"))
        {
            Some(text.as_str())
        } else {
            None
        };
        let credentials = self.credentials(key, param);
        let input = given
            .iter()
            .map(|(name, value)| (name.clone(), SecretString::from(value.clone())))
            .collect();
        validate_environment(input, &credentials)
            .into_iter()
            .map(|(name, value)| (name, value.expose_secret().to_owned()))
            .collect()
    }

    fn video<'media>(
        &'media self,
        value: &'media SuppliedMedia,
        reader: &'media mut Cursor<&'media [u8]>,
    ) -> MediaBody<'media> {
        match value {
            SuppliedMedia::Text(text) => MediaBody::Text(text),
            SuppliedMedia::Bytes(data) => {
                *reader = Cursor::new(data);
                let name = self.upload.as_ref().map(|file| file.filename.as_str());
                MediaBody::Stream { name, reader }
            }
            SuppliedMedia::File(file) => MediaBody::Bytes(&file.content),
            SuppliedMedia::List(items) => match items.first() {
                Some(first) => self.video(first, reader),
                None => MediaBody::Text(""),
            },
        }
    }

    fn file(&self, part: MultipartPart<'_>) -> io::Result<RequestFile> {
        let mut file = request_file(part, None)?;
        if let Some(upload) = &self.upload {
            file.filename = Some(upload.filename.clone());
            file.content_type = upload.content_type.clone().or(file.content_type);
        }
        Ok(file)
    }
}

impl VideoGenerationProviders for Provider<'_> {
    type Config = Self;
    type Source = Transport;

    fn video_config(&self, tag: &VideoConfigTag) -> Option<(&Self, &Transport)> {
        matches!(tag, VideoConfigTag::OpenAi).then_some((self, self.clients))
    }
}

impl VideoContentProviders for Provider<'_> {
    type Config = Self;
    type Source = Transport;

    fn video_config(
        &self,
        provider: ProviderId,
    ) -> Result<Selection<'_, Self>, VideoSelectionError> {
        let tag = get_provider_video_config(None, provider)?;
        Ok(matches!(tag, Some(VideoConfigTag::OpenAi)).then_some((self, self.clients)))
    }
}

impl VideoStatusProviders for Provider<'_> {
    type Factories = Transport;

    fn video_config(
        &self,
        provider: ProviderId,
    ) -> Result<Option<&StatusConfig<'_, Transport>>, VideoSelectionError> {
        let tag = get_provider_video_config(None, provider)?;
        Ok(matches!(tag, Some(VideoConfigTag::OpenAi)).then_some(self))
    }
}

macro_rules! lookup {
    ($port:ident,$config:ident) => {
        impl $port for Provider<'_> {
            fn video_config(&self, tag: &VideoConfigTag) -> Option<&dyn $config> {
                matches!(tag, VideoConfigTag::OpenAi).then_some(self)
            }
        }
    };
}

lookup!(VideoConfigLookup, VideoRemixListConfig);
lookup!(VideoEditConfigLookup, BaseVideoConfig);
lookup!(VideoExtensionConfigLookup, BaseVideoConfig);
