use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_config::sections::regional_host_keys::Settings as RegionalKeys;
use betterlite_config::sections::{compatible_provider_settings, compatible_providers_m_z};
use betterlite_config::types::Config;
use betterlite_http::gigachat_tokens::authenticator::GigachatAuthenticator;
use betterlite_http::gigachat_tokens::runtime::SystemRuntime;
use betterlite_http::gigachat_tokens::tokens::GigachatTokens;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::user_url::fetch::UserUrlFetcher;
use betterlite_http::user_url::validate::SystemResolver;
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::lookup::info::ModelQuery;
use betterlite_models::lookup::resolve::find_info;
use betterlite_openai::gigachat_chat::config::GigachatBearer;
use betterlite_openai::gigachat_files::GigachatFileUploader;
use betterlite_openai::gigachat_utils::{IdSource, UuidIds};
use betterlite_redact::error::RedactionError;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_tokenizer::model_capabilities::BEDROCK_NAMES;

use crate::bedrock_dispatch::runtime::user_urls;
use crate::embedding_rerank_providers::FamilySettings;
use crate::hosted_platform_dispatch::gateway::HostedSettings;
use crate::regional_host_dispatch::gigachat::{
    self, GigachatFilesSettings, GigachatTokenBearer, GigachatUploadDeps, ProxiedGigachatTransport,
};
use crate::self_hosted_dispatch::runtime::MediaClient;

// The image upload cache LiteLLM keeps in one process-wide dict becomes one map per deployment.
const UPLOADER_CAPACITY: usize = 1024;

pub type Uploader = Arc<GigachatFileUploader<ProxiedGigachatTransport, SystemResolver>>;

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ReasoningFlags {
    pub(crate) supports_reasoning: bool,
    pub(crate) supports_adaptive_thinking: bool,
}

pub struct RegionalRuntime {
    pub(crate) keys: RegionalKeys,
    pub(super) urls: UserUrlFetcher<SystemResolver>,
    pub(super) client: ProxiedClient,
    // the one bundled model cost map, for the capability answers a provider config asks the catalog
    pub(super) catalog: Arc<ModelCatalog>,
    pub(crate) redactor: Redactor,
    pub(crate) tokens: Arc<dyn GigachatTokens>,
    pub(super) uploaders: Mutex<HashMap<String, Uploader>>,
    // the three config sections the embedding and rerank family reads per request
    pub(crate) embedding_rerank: FamilySettings,
    // the six hosted platforms' keys, handler flag and cost map
    pub(crate) hosted: HostedSettings,
    pub(crate) compatible: compatible_provider_settings::Settings,
    pub(crate) compatible_m_z: compatible_providers_m_z::Settings,
    // the live reader every per-call provider variable goes through, so a manager-held or rotated value reaches the next call
    pub(crate) secrets: LiveSecrets,
}

// The token cache and the uploaders stay out of the Debug text, as AnthropicRuntime's do.
impl fmt::Debug for RegionalRuntime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RegionalRuntime").finish_non_exhaustive()
    }
}

impl RegionalRuntime {
    pub fn new(
        config: &Config,
        client: &ProxiedClient,
        catalog: Arc<ModelCatalog>,
        secrets: LiveSecrets,
    ) -> Result<Self, RegionalRuntimeError> {
        let media = MediaClient {
            client: Arc::new(client.clone()),
            urls: user_urls(config),
        };
        Self::with_media(config, media, catalog, secrets)
    }

    pub fn with_media(
        config: &Config,
        media: MediaClient,
        catalog: Arc<ModelCatalog>,
        secrets: LiveSecrets,
    ) -> Result<Self, RegionalRuntimeError> {
        let client = Arc::unwrap_or_clone(media.client);
        let tokens: Arc<dyn GigachatTokens> = Arc::new(GigachatAuthenticator::new(
            secrets.clone(),
            client.client.clone(),
            SystemRuntime,
        ));
        let hosted = HostedSettings {
            keys: config.sections.hosted_platform_keys.clone(),
            experimental_handler: config.sections.openai_provider.experimental_handler,
            catalog: Arc::clone(&catalog),
            embedding_format: config.sections.openai_provider.embedding_format.clone(),
        };
        Ok(Self {
            keys: config.sections.regional_host_keys.clone(),
            urls: media.urls,
            client,
            catalog,
            redactor: Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH)?,
            tokens,
            uploaders: Mutex::new(HashMap::new()),
            embedding_rerank: FamilySettings {
                provider: config.sections.embedding_provider_settings.clone(),
                host: config.sections.embedding_host_settings.clone(),
                voyage: config.sections.voyage_credentials.clone(),
            },
            hosted,
            compatible: config.sections.compatible_provider_settings.clone(),
            compatible_m_z: config.sections.compatible_providers_m_z.clone(),
            secrets,
        })
    }

    pub(crate) fn reasoning_flags(&self, model: &str, provider: &str) -> ReasoningFlags {
        let query = ModelQuery {
            model,
            provider: Some(provider),
        };
        let Ok(Some(info)) = find_info(&self.catalog, &BEDROCK_NAMES, &query) else {
            return ReasoningFlags::default();
        };
        ReasoningFlags {
            supports_reasoning: info.capabilities.supports_reasoning.unwrap_or_default(),
            supports_adaptive_thinking: info
                .capabilities
                .supports_adaptive_thinking
                .unwrap_or_default(),
        }
    }

    // The uploader for this deployment, built from the first request's credentials and kept after it.
    #[must_use]
    pub fn uploader(&self, model_id: &str, settings: &GigachatFilesSettings<'_>) -> Uploader {
        let mut uploaders = self
            .uploaders
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(stored) = uploaders.get(model_id) {
            return Arc::clone(stored);
        }
        let ids: Arc<dyn IdSource> = Arc::new(UuidIds);
        let bearer: Arc<dyn GigachatBearer> = Arc::new(GigachatTokenBearer {
            tokens: Arc::clone(&self.tokens),
        });
        let deps = GigachatUploadDeps {
            client: &self.client,
            urls: &self.urls,
            bearer,
            ids,
        };
        let built = Arc::new(gigachat::uploader(&deps, settings, UPLOADER_CAPACITY));
        uploaders.insert(model_id.to_owned(), Arc::clone(&built));
        built
    }
}

#[derive(Debug, thiserror::Error)]
pub enum RegionalRuntimeError {
    #[error(transparent)]
    Redact(#[from] RedactionError),
}
