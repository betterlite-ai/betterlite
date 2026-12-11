use std::collections::BTreeMap;
use std::future::ready;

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
impl RemoteMediaFetcher for Fetcher<'_> {
    fn convert_url(
        &self,
        url: &str,
    ) -> impl Future<Output = Result<String, ImageFetchError>> + Send {
        ready(
            self.0
                .get(url)
                .cloned()
                .ok_or_else(|| ImageFetchError::Disabled {
                    url: url.to_owned(),
                }),
        )
    }
    fn convert_urls(
        &self,
        urls: &[String],
    ) -> impl Future<Output = Result<Vec<String>, ImageFetchError>> + Send {
        ready(
            urls.iter()
                .map(|url| {
                    self.0
                        .get(url)
                        .cloned()
                        .ok_or_else(|| ImageFetchError::Disabled { url: url.clone() })
                })
                .collect(),
        )
    }
}
