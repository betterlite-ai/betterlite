use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use betterlite_config::sections::self_hosted_dispatch::Settings as SectionSettings;
use betterlite_config::types::Config;
use betterlite_context::local_ttl_cache::CacheError;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::user_url::fetch::UserUrlFetcher;
use betterlite_http::user_url::validate::SystemResolver;
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::source::{CatalogSnapshot, CatalogStore};
use betterlite_prompts::factory::PromptFactory;
use betterlite_prompts::factory::hub::Hub;
use betterlite_prompts::media_fetch::fetcher::Fetcher;
use betterlite_redact::error::RedactionError;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_tokenizer::count::Counter;
use betterlite_tokenizer::count::error::CountError;
use betterlite_tokenizer::count::runtime::runtime_counter;

use crate::bedrock_dispatch::runtime::user_urls;

pub struct MediaClient {
    pub client: Arc<ProxiedClient>,
    pub urls: UserUrlFetcher<SystemResolver>,
}

// The server supplies a live policy. Standalone clients use the policy from their config.
pub trait MediaSource {
    fn media_client(&self, config: &Config) -> MediaClient;
}

impl MediaSource for ProxiedClient {
    fn media_client(&self, config: &Config) -> MediaClient {
        MediaClient {
            client: Arc::new(self.clone()),
            urls: user_urls(config),
        }
    }
}

impl MediaSource for Arc<ProxiedClient> {
    fn media_client(&self, config: &Config) -> MediaClient {
        MediaClient {
            client: Self::clone(self),
            urls: user_urls(config),
        }
    }
}

// One server's self-hosted settings, environment and redactor, built once and shared by every deployment.
pub struct SelfHostedRuntime {
    pub settings: SectionSettings,
    pub environment: BTreeMap<String, String>,
    pub redactor: Redactor,
    // the token counter the self-hosted replies fall back to when the upstream sends no usage of its own
    pub counter: Arc<Counter>,
    // the ollama image fetch reads remote images through this, as _complete_ollama's transform does
    pub fetcher: Fetcher<SystemResolver>,
    // the prompt factory the triton and petals renders call, with no hub behind it as the Anthropic runtime keeps its own
    pub prompt_factory: PromptFactory,
}

// The redactor stays out of the Debug text, as RegionalRuntime's does.
impl fmt::Debug for SelfHostedRuntime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SelfHostedRuntime").finish_non_exhaustive()
    }
}

impl SelfHostedRuntime {
    pub fn new(
        config: &Config,
        environment: BTreeMap<String, String>,
        media_source: &dyn MediaSource,
        catalog: &Arc<ModelCatalog>,
    ) -> Result<Self, SelfHostedRuntimeError> {
        let media = media_source.media_client(config);
        // the caller hands this runtime one catalog, so its counter reads a store no reload reaches
        let model_cost = CatalogStore::from(Arc::new(CatalogSnapshot::from(Arc::clone(catalog))));
        Ok(Self {
            settings: config.sections.self_hosted_dispatch.clone(),
            environment,
            redactor: Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH)?,
            counter: Arc::new(runtime_counter(
                config,
                &media.client,
                &Arc::new(model_cost),
            )?),
            fetcher: media.fetcher(config)?,
            prompt_factory: PromptFactory {
                cache: Mutex::new(BTreeMap::new()),
                hub: Hub::Unreachable,
            },
        })
    }
}

impl MediaClient {
    pub(crate) fn fetcher(self, config: &Config) -> Result<Fetcher<SystemResolver>, CacheError> {
        Fetcher::new(
            self.client.as_ref().clone(),
            self.urls,
            config.sections.image_url_download.max_download_size_mb,
            Arc::new(|| {
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0.0_f64, |elapsed| elapsed.as_secs_f64())
            }),
        )
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SelfHostedRuntimeError {
    #[error(transparent)]
    Redact(#[from] RedactionError),
    #[error("the self-hosted token counter could not be built")]
    Counter(#[from] CountError),
    #[error("the self-hosted image fetcher could not be built")]
    Fetch(#[from] CacheError),
}
