use std::collections::BTreeMap;
use std::future::ready;

use betterlite_models::decisions::Json;
use betterlite_models::model_capability_predicates::{CapabilityPredicates, CapabilityRequest};
use betterlite_prompts::media::inline::RemoteMediaFetcher;
use betterlite_prompts::media_fetch::error::ImageFetchError;

pub(super) struct Capabilities(pub bool);
impl CapabilityPredicates for Capabilities {
    fn supports_factory(
        &mut self,
        _: &CapabilityRequest<'_>,
        _: &str,
    ) -> impl Future<Output = bool> {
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

pub(super) struct Fetcher<'input>(pub &'input BTreeMap<String, String>);
impl Fetcher<'_> {
    fn lookup(&self, url: &str) -> Result<&str, ImageFetchError> {
        self.0.get(url).map_or_else(
            || {
                Err(ImageFetchError::Disabled {
                    url: url.to_owned(),
                })
            },
            |data| Ok(data.as_str()),
        )
    }
}

impl RemoteMediaFetcher for Fetcher<'_> {
    fn convert_url(&self, url: &str) -> impl Future<Output = Result<String, ImageFetchError>> {
        ready(self.lookup(url).map(str::to_owned))
    }
    fn convert_urls(
        &self,
        urls: &[String],
    ) -> impl Future<Output = Result<Vec<String>, ImageFetchError>> {
        ready(
            urls.iter()
                .map(|url| self.lookup(url).map(str::to_owned))
                .collect(),
        )
    }
}
