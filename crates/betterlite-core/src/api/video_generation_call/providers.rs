use betterlite_models::decisions::Json;
use indexmap::IndexMap;

use crate::api::video_records::VideoCreateOptionalRequestParams; // ast-grep-ignore: no-long-names
use crate::api::video_selection::VideoConfigTag;
use crate::api::videos_http_transport::client::ClientSource;
use crate::api::videos_http_transport::video_config::{Params, VideoHttpConfig};

// B3332's get_provider_video_config answers a tag, and the caller installs the config and client source it built for it
pub trait VideoGenerationProviders: Send + Sync {
    type Config: VideoGenerationConfig;
    type Source: ClientSource;

    fn video_config(&self, tag: &VideoConfigTag) -> Option<(&Self::Config, &Self::Source)>;
}

// B3331's map_openai_params, which every video provider config owns; drop_params is B198's switch
pub trait VideoGenerationConfig: VideoHttpConfig {
    fn map_openai_params(
        &self,
        // ast-grep-ignore: no-long-names
        options: &VideoCreateOptionalRequestParams,
        model: &str,
        drop_params: bool,
    ) -> Params;
}

// OpenAIVideoConfig's map_openai_params hands every option on unchanged, loose keywords too; every OpenAI video config shares it
#[must_use]
// ast-grep-ignore: no-long-names
pub fn openai_video_params(options: &VideoCreateOptionalRequestParams) -> Params {
    let mut params = Params::new();
    for (name, value) in [
        ("model", &options.model),
        ("resolution", &options.resolution),
        ("seconds", &options.seconds),
        ("size", &options.size),
        ("user", &options.user),
    ] {
        if let Some(text) = value {
            params.insert(name.to_owned(), Json::Text(text.clone()));
        }
    }
    if let Some(image) = &options.image {
        params.insert("image".to_owned(), image.clone());
    }
    if let Some(parameters) = &options.parameters {
        params.insert(
            "parameters".to_owned(),
            Json::Object(parameters.clone().into_iter().collect()),
        );
    }
    if let Some(characters) = &options.characters {
        params.insert(
            "characters".to_owned(),
            Json::List(characters.iter().map(text_map).collect()),
        );
    }
    if let Some(headers) = &options.extra_headers {
        params.insert("extra_headers".to_owned(), text_map(headers));
    }
    if let Some(body) = &options.extra_body {
        params.insert("extra_body".to_owned(), text_map(body));
    }
    params.extend(options.extra.clone());
    params
}

fn text_map(entries: &IndexMap<String, String>) -> Json {
    Json::Object(
        entries
            .iter()
            .map(|(name, value)| (name.clone(), Json::Text(value.clone())))
            .collect(),
    )
}
