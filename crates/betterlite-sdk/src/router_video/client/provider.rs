use std::io::{self, Cursor};

use betterlite_core::api::bfl::edit::media::SuppliedMedia;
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
use betterlite_openai::videos::config::{VideoCredentials, validate_environment};
use secrecy::{ExposeSecret as _, SecretString};

use super::{Provider, VideoClient};

// Three transports use distinct environment types but the same credentials and base URL.
macro_rules! environment {
    ($failure:ty) => {
        fn validate_environment(&self, request: VideoEnvironment<'_>) -> Headers {
            self.headers(request.headers, request.api_key, request.litellm_params)
        }

        fn get_complete_url(
            &self,
            _model: &str,
            api_base: Option<&str>,
            _params: &Params,
        ) -> Result<String, $failure> {
            Ok(complete_url(api_base))
        }
    };
}

mod character;
mod edit;
mod generation;
mod retrieve;

impl Provider<'_> {
    fn credentials(&self, key: Option<&SecretString>, param: Option<&str>) -> VideoCredentials {
        let settings = &self.sdk.settings;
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
        let param = params
            .and_then(|fields| fields.get("api_key"))
            .and_then(|value| {
                if let Json::Text(text) = value {
                    return Some(text.as_str());
                }
                None
            });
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

    fn video<'a>(
        &'a self,
        value: &'a SuppliedMedia,
        reader: &'a mut Cursor<&'a [u8]>,
    ) -> MediaBody<'a> {
        let Some(upload) = &self.upload else {
            return media(value);
        };
        *reader = Cursor::new(&upload.bytes);
        MediaBody::Stream {
            name: Some(&upload.filename),
            reader,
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

fn media(value: &SuppliedMedia) -> MediaBody<'_> {
    match value {
        SuppliedMedia::Bytes(data) => MediaBody::Bytes(data),
        SuppliedMedia::File(file) => MediaBody::Bytes(&file.content),
        SuppliedMedia::Text(text) => MediaBody::Text(text),
        SuppliedMedia::List(items) => items.first().map_or(MediaBody::Text(""), media),
    }
}

impl VideoGenerationProviders for Provider<'_> {
    type Config = Self;
    type Source = VideoClient;

    fn video_config(&self, tag: &VideoConfigTag) -> Option<(&Self, &VideoClient)> {
        matches!(tag, VideoConfigTag::OpenAi).then_some((self, self.sdk))
    }
}

impl VideoContentProviders for Provider<'_> {
    type Config = Self;
    type Source = VideoClient;

    fn video_config(
        &self,
        provider: ProviderId,
    ) -> Result<Selection<'_, Self>, VideoSelectionError> {
        let tag = get_provider_video_config(None, provider)?;
        Ok(tag
            .as_ref()
            .and_then(|found| VideoGenerationProviders::video_config(self, found)))
    }
}

impl VideoStatusProviders for Provider<'_> {
    type Factories = VideoClient;

    fn video_config(
        &self,
        provider: ProviderId,
    ) -> Result<Option<&StatusConfig<'_, VideoClient>>, VideoSelectionError> {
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
