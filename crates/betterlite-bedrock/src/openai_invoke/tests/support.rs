#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::future::ready;
use std::sync::atomic::{AtomicUsize, Ordering};

use betterlite_config::sections::drop_params::Settings;
use betterlite_models::decisions::Json;
use betterlite_models::model_capability_predicates::{CapabilityPredicates, CapabilityRequest};
use betterlite_openai::chat::ChatMessage;
use betterlite_openai::chat_content::{ChatContent, RefuseDownloads};
use betterlite_openai::compatible_wire::ChatParams;
use betterlite_openai::openai_base_config::{
    CatalogCapabilities, ConfigFamily, Headers, OpenAiConfig, OpenAiSettings,
};
use betterlite_prompts::media::inline::RemoteMediaFetcher;
use betterlite_prompts::media_fetch::error::ImageFetchError;

use crate::model_routes::ParamMap;
use crate::openai_invoke::Surface;
use crate::openai_invoke::body::{BodyError, TransformMode, transform_request};
use crate::openai_invoke::params::{Mapping, MappingError, map_params};

pub(super) struct Capabilities(pub bool);

impl CapabilityPredicates for Capabilities {
    fn supports_factory(
        &mut self,
        request: &CapabilityRequest<'_>,
        key: &str,
    ) -> impl Future<Output = bool> {
        assert_eq!(request.custom_llm_provider, Some("bedrock"));
        assert_eq!(key, "supports_reasoning");
        ready(self.0)
    }
    fn declared_value_factory(
        &mut self,
        _: &CapabilityRequest<'_>,
        _: &str,
    ) -> impl Future<Output = Option<String>> {
        ready(None)
    }
    fn is_explicitly_disabled_factory(
        &mut self,
        _: &CapabilityRequest<'_>,
        _: &str,
    ) -> impl Future<Output = bool> {
        ready(false)
    }
    fn supports_native_streaming(
        &mut self,
        _: &CapabilityRequest<'_>,
    ) -> impl Future<Output = Json> {
        ready(Json::Bool(false))
    }
    fn supports_response_schema(
        &mut self,
        _: &CapabilityRequest<'_>,
    ) -> impl Future<Output = bool> {
        ready(false)
    }
}

pub(super) fn config() -> OpenAiConfig {
    OpenAiConfig {
        family: ConfigFamily::Other,
        api_key: None,
        headers: Headers::new(),
        settings: OpenAiSettings::default(),
    }
}

pub(super) fn catalog() -> CatalogCapabilities {
    CatalogCapabilities {
        chat_models: BTreeSet::new(),
        text_models: BTreeSet::new(),
    }
}

pub(super) async fn mapped(
    model: &str,
    requested: &str,
    existing: &str,
    flags: [bool; 3],
) -> Result<ParamMap, MappingError> {
    let mut settings = Settings::default();
    settings.policy.global_drop_params = flags[0];
    map_params(
        Mapping {
            parent: ChatParams {
                config: &config(),
                catalog: &catalog(),
                replace_max_completion_tokens: flags[2],
            },
            model,
            requested: &serde_json::from_str(requested).unwrap(),
            existing: &serde_json::from_str(existing).unwrap(),
            settings: &settings,
            drop_params: flags[1],
        },
        &mut Capabilities(true),
    )
    .await
}

#[derive(Default)]
pub(super) struct Fetcher {
    pub data: BTreeMap<String, String>,
    pub sequential: AtomicUsize,
    pub concurrent: AtomicUsize,
}

impl Fetcher {
    fn lookup(&self, url: &str) -> Result<String, ImageFetchError> {
        self.data
            .get(url)
            .cloned()
            .ok_or_else(|| ImageFetchError::Disabled {
                url: url.to_owned(),
            })
    }
}

impl RemoteMediaFetcher for Fetcher {
    fn convert_url(&self, url: &str) -> impl Future<Output = Result<String, ImageFetchError>> {
        self.sequential.fetch_add(1, Ordering::SeqCst);
        ready(self.lookup(url))
    }
    fn convert_urls(
        &self,
        urls: &[String],
    ) -> impl Future<Output = Result<Vec<String>, ImageFetchError>> {
        self.concurrent.fetch_add(1, Ordering::SeqCst);
        ready(urls.iter().map(|url| self.lookup(url)).collect())
    }
}

pub(super) const IMAGE: &str = r#"[{"role":"user","content":[{"type":"image_url","image_url":{"url":"http://fixture.test/image","detail":"high","format":"png"}}]}]"#;

pub(super) async fn body(
    surface: Surface,
    mode: TransformMode,
    messages: &str,
    options: &str,
    fetcher: &Fetcher,
) -> Result<String, BodyError> {
    let chat: Vec<ChatMessage> = serde_json::from_str(messages).unwrap();
    let request = ChatContent {
        model: "bedrock/openai/eu-west-1/model",
        messages: &chat,
        optional_params: &serde_json::from_str(options).unwrap(),
        provider: Some("bedrock"),
        api_base: None,
        global_api_base: None,
        openai_system_messages_first: false,
        environment: &BTreeMap::new(),
        downloads: &RefuseDownloads,
    };
    Ok(serde_json::to_string(&transform_request(surface, request, mode, fetcher).await?).unwrap())
}
