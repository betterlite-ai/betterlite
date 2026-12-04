use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use betterlite_config::sections::compatible_embedding_settings;
use betterlite_config::sections::self_hosted_dispatch::Settings as SectionSettings;
use betterlite_config::tls::Verification;
use betterlite_config::types::Config;
use betterlite_context::local_ttl_cache::CacheError;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::user_url::fetch::UserUrlFetcher;
use betterlite_http::user_url::validate::{SystemResolver, UrlValidator};
use betterlite_models::catalog::ModelCatalog;
use betterlite_prompts::factory::PromptFactory;
use betterlite_prompts::factory::hub::Hub;
use betterlite_prompts::media_fetch::fetcher::Fetcher;
use betterlite_redact::error::RedactionError;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_tokenizer::count::Counter;
use betterlite_tokenizer::count::error::CountError;
use betterlite_tokenizer::count::runtime::runtime_counter;

// One server's self-hosted settings, environment and redactor, built once and shared by every deployment.
pub struct SelfHostedRuntime {
    pub settings: SectionSettings,
    pub compatible: compatible_embedding_settings::Settings,
    pub globals: compatible_embedding_settings::Globals,
    pub environment: BTreeMap<String, String>,
    pub redactor: Redactor,
    // the token counter the self-hosted replies fall back to when the upstream sends no usage of its own
    pub counter: Arc<Counter>,
    // the ollama image fetch reads remote images through this, as _complete_ollama's transform does
    pub fetcher: Fetcher<SystemResolver>,
    // the prompt factory the triton and petals renders call, with no hub behind it as the Anthropic runtime keeps its own
    pub prompt_factory: PromptFactory,
    // general_settings.always_include_stream_usage, which the chat route's stream usage policy and its text cleanup read
    pub always_include_stream_usage: Option<bool>,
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
        client: &Arc<ProxiedClient>,
        catalog: &Arc<ModelCatalog>,
    ) -> Result<Self, SelfHostedRuntimeError> {
        let settings = config.sections.self_hosted_dispatch.clone();
        let globals = compatible_embedding_settings::Globals {
            api_base: settings.api_base.clone(),
            api_key: settings.api_key.clone(),
            openai_like_key: None,
            cometapi_key: None,
        };
        Ok(Self {
            settings,
            compatible: config.sections.compatible_embedding_settings.clone(),
            globals,
            environment,
            redactor: Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH)?,
            counter: Arc::new(runtime_counter(config, client, catalog)?),
            fetcher: fetcher(config, client)?,
            prompt_factory: PromptFactory {
                cache: Mutex::new(BTreeMap::new()),
                hub: Hub::Unreachable,
            },
            always_include_stream_usage: config.sections.pre_call.always_include_stream_usage,
        })
    }
}

// The ollama image fetch reads through the same user-url policy the Anthropic runtime applies.
fn fetcher(config: &Config, client: &ProxiedClient) -> Result<Fetcher<SystemResolver>, CacheError> {
    let policy = &config.sections.user_url_policy;
    let validator = UrlValidator::new(
        SystemResolver,
        &policy.user_url_allowed_hosts,
        &Verification::Enabled,
    );
    let max_download_size_mb = config.sections.image_url_download.max_download_size_mb;
    Fetcher::new(
        client.clone(),
        UserUrlFetcher {
            validator,
            validation: policy.user_url_validation,
        },
        max_download_size_mb,
        Arc::new(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0.0_f64, |elapsed| elapsed.as_secs_f64())
        }),
    )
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
