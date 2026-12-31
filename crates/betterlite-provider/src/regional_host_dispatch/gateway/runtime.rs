use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_config::sections::regional_host_keys::Settings as RegionalKeys;
use betterlite_config::sections::{compatible_provider_settings, compatible_providers_m_z};
use betterlite_config::types::Config;
use betterlite_http::gigachat_tokens::authenticator::GigachatAuthenticator;
use betterlite_http::gigachat_tokens::runtime::SystemRuntime;
use betterlite_http::gigachat_tokens::tokens::GigachatTokens;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::user_url::fetch::UserUrlFetcher;
use betterlite_http::user_url::validate::SystemResolver;
use betterlite_models::lookup::info::ModelQuery;
use betterlite_models::lookup::resolve::find_info;
use betterlite_models::reload::CatalogInput;
use betterlite_models::source::CatalogStore;
use betterlite_openai::gigachat_chat::config::{GigachatBearer, GigachatImageUploader};
use betterlite_openai::gigachat_chat::error::GigaChatError;
use betterlite_openai::gigachat_files::GigachatFileUploader;
use betterlite_openai::gigachat_utils::{UuidIds, get_api_base};
use betterlite_redact::error::RedactionError;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_tokenizer::model_capabilities::BEDROCK_NAMES;
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};
use sha2::digest::Output;
use sha2::{Digest as _, Sha256};
use tokio::sync::OnceCell;

use crate::embedding_rerank_providers::FamilySettings;
use crate::hosted_platform_dispatch::gateway::HostedSettings;
use crate::regional_host_dispatch::gigachat::{
    self, ChatUploads, FixedBearer, GigachatFilesSettings, GigachatTokenBearer, GigachatUploadDeps,
    ProxiedGigachatTransport,
};
use crate::self_hosted_dispatch::runtime::MediaSource;

const UPLOADER_CAPACITY: usize = 1024;
pub(super) const MAX_UPLOADERS: usize = 32;

#[derive(Eq, Hash, PartialEq)]
pub(super) struct Identity {
    deployment: String,
    base: String,
    credentials: Option<Output<Sha256>>,
    token: Option<Output<Sha256>>,
}

pub type Uploader<'call> = Arc<Upload<'call>>;

pub enum Upload<'call> {
    Request(Box<Attempt<'call>>),
    Files(Box<GigachatFileUploader<ProxiedGigachatTransport, SystemResolver>>),
}

pub struct Attempt<'call> {
    runtime: &'call RegionalRuntime,
    model_id: &'call str,
    settings: &'call GigachatFilesSettings<'call>,
    snapshot: OnceCell<Snapshot>,
}

struct Snapshot {
    token: SecretString,
    files: Arc<dyn GigachatImageUploader>,
}

#[async_trait]
impl GigachatBearer for Attempt<'_> {
    async fn access_token(
        &self,
        _credentials: Option<&SecretString>,
    ) -> Result<SecretString, GigaChatError> {
        let snapshot = self
            .snapshot
            .get_or_try_init(|| async {
                let token = gigachat::chat_token(
                    &self.runtime.secrets,
                    &self.runtime.tokens,
                    self.settings.credentials,
                )
                .await?;
                let files = self
                    .runtime
                    .files(self.model_id, self.settings, Some(&token));
                Ok::<_, GigaChatError>(Snapshot { token, files })
            })
            .await?;
        Ok(snapshot.token.clone())
    }
}

impl ChatUploads for Upload<'_> {
    fn chat_bearer(&self) -> Option<&dyn GigachatBearer> {
        match self {
            Self::Request(attempt) => Some(attempt.as_ref()),
            Self::Files(_) => None,
        }
    }
}

#[async_trait]
impl GigachatImageUploader for Upload<'_> {
    async fn upload(&self, image_url: &str) -> Option<String> {
        match self {
            Self::Request(attempt) => {
                if let Some(snapshot) = attempt.snapshot.get() {
                    return snapshot.files.upload(image_url).await;
                }
                let live = attempt.runtime.build_files(attempt.settings, None);
                live.upload(image_url).await
            }
            Self::Files(files) => files.upload(image_url).await,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ReasoningFlags {
    pub(crate) supports_reasoning: bool,
    pub(crate) supports_adaptive_thinking: bool,
}

pub struct RegionalRuntime {
    pub(crate) keys: RegionalKeys,
    pub(super) urls: UserUrlFetcher<SystemResolver>,
    pub(super) client: ProxiedClient,
    pub(super) model_cost: Arc<CatalogStore>,
    pub(crate) redactor: Redactor,
    pub(crate) tokens: Arc<dyn GigachatTokens>,
    pub(super) uploaders: Mutex<IndexMap<Identity, Uploader<'static>>>,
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
    pub fn new<Source: CatalogInput>(
        config: &Config,
        media_source: &dyn MediaSource,
        catalog: Arc<Source>,
        secrets: LiveSecrets,
    ) -> Result<Self, RegionalRuntimeError> {
        let media = media_source.media_client(config);
        let client = Arc::unwrap_or_clone(media.client);
        let tokens: Arc<dyn GigachatTokens> = Arc::new(GigachatAuthenticator::new(
            secrets.clone(),
            client.client.clone(),
            SystemRuntime,
        ));
        let model_cost = catalog.into_store();
        let hosted = HostedSettings {
            keys: config.sections.hosted_platform_keys.clone(),
            experimental_handler: config.sections.openai_provider.experimental_handler,
            catalog: Arc::clone(&model_cost.load().catalog),
            embedding_format: config.sections.openai_provider.embedding_format.clone(),
        };
        Ok(Self {
            keys: config.sections.regional_host_keys.clone(),
            urls: media.urls,
            client,
            model_cost,
            redactor: Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH)?,
            tokens,
            uploaders: Mutex::default(),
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
        let Ok(Some(info)) = find_info(&self.model_cost.load().catalog, &BEDROCK_NAMES, &query)
        else {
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

    // A chat owns its pending authentication even when concurrent requests use the same deployment.
    #[must_use]
    pub fn uploader<'call>(
        &'call self,
        model_id: &'call str,
        settings: &'call GigachatFilesSettings<'call>,
    ) -> Uploader<'call> {
        // Standalone callers can omit the endpoint entirely and share the default downloader.
        if settings.api_base.or(settings.api_base_env).is_none() {
            return self.files(model_id, settings, None);
        }
        Arc::new(Upload::Request(Box::new(Attempt {
            runtime: self,
            model_id,
            settings,
            snapshot: OnceCell::new(),
        })))
    }

    fn files(
        &self,
        model_id: &str,
        settings: &GigachatFilesSettings<'_>,
        token: Option<&SecretString>,
    ) -> Uploader<'static> {
        let fingerprint = |value: &SecretString| Sha256::digest(value.expose_secret().as_bytes());
        let identity = Identity {
            deployment: model_id.to_owned(),
            base: get_api_base(settings.api_base, settings.api_base_env),
            credentials: settings.credentials.map(fingerprint),
            token: token.map(fingerprint),
        };
        let mut uploaders = self
            .uploaders
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(stored) = uploaders.get(&identity) {
            return Arc::clone(stored);
        }
        if uploaders.len() == MAX_UPLOADERS {
            uploaders.shift_remove_index(0);
        }
        // A fixed bearer needs no copy of the account's long-lived OAuth credentials.
        let resolved = GigachatFilesSettings {
            api_base: Some(&identity.base),
            api_base_env: None,
            credentials: if token.is_some() {
                None
            } else {
                settings.credentials
            },
        };
        let files = self.build_files(&resolved, token);
        let built = Arc::new(Upload::Files(Box::new(files)));
        uploaders.insert(identity, Arc::clone(&built));
        built
    }

    fn build_files(
        &self,
        settings: &GigachatFilesSettings<'_>,
        token: Option<&SecretString>,
    ) -> GigachatFileUploader<ProxiedGigachatTransport, SystemResolver> {
        // A standalone upload authenticates after download, too late to safely reuse an ID.
        let (bearer, capacity) = token.map_or_else(
            || {
                let live: Arc<dyn GigachatBearer> = Arc::new(GigachatTokenBearer {
                    tokens: Arc::clone(&self.tokens),
                });
                (live, 0)
            },
            |value| {
                let fixed: Arc<dyn GigachatBearer> = Arc::new(FixedBearer(value.clone()));
                (fixed, UPLOADER_CAPACITY)
            },
        );
        let deps = GigachatUploadDeps {
            client: &self.client,
            urls: &self.urls,
            bearer,
            ids: Arc::new(UuidIds),
        };
        gigachat::uploader(&deps, settings, capacity)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum RegionalRuntimeError {
    #[error(transparent)]
    Redact(#[from] RedactionError),
}
