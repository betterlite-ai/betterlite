use std::collections::BTreeMap;

use betterlite_models::decisions::Json;
use betterlite_models::model_capability_predicates::{CapabilityPredicates, CapabilityRequest};
use betterlite_prompts::media::inline::RemoteMediaFetcher;
use betterlite_prompts::media_fetch::error::ImageFetchError;

pub(super) struct Capabilities(pub bool);
impl CapabilityPredicates for Capabilities {
    async fn supports_factory(&mut self, _: &CapabilityRequest<'_>, _: &str) -> bool {
        self.0
    }
    async fn declared_value_factory(
        &mut self,
        _: &CapabilityRequest<'_>,
        _: &str,
    ) -> Option<String> {
        None
    }
    async fn is_explicitly_disabled_factory(&mut self, _: &CapabilityRequest<'_>, _: &str) -> bool {
        false
    }
    async fn supports_native_streaming(&mut self, _: &CapabilityRequest<'_>) -> Json {
        Json::Bool(false)
    }
    async fn supports_response_schema(&mut self, _: &CapabilityRequest<'_>) -> bool {
        false
    }
}

pub(super) struct Fetcher<'input>(pub &'input BTreeMap<String, String>);
impl Fetcher<'_> {
    fn lookup(&self, url: &str) -> Result<&str, ImageFetchError> {
        match self.0.get(url) {
            Some(data) => Ok(data.as_str()),
            None => Err(ImageFetchError::Disabled {
                url: url.to_owned(),
            }),
        }
    }
}

impl RemoteMediaFetcher for Fetcher<'_> {
    async fn convert_url(&self, url: &str) -> Result<String, ImageFetchError> {
        self.lookup(url).map(str::to_owned)
    }
    async fn convert_urls(&self, urls: &[String]) -> Result<Vec<String>, ImageFetchError> {
        urls.iter()
            .map(|url| self.lookup(url).map(str::to_owned))
            .collect()
    }
}
