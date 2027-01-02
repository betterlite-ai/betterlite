use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use betterlite_anthropic::anthropic_capability_catalog::CatalogSources;
use betterlite_config::loader::startup::process_environment;
use betterlite_config::sections::Section as _;
use betterlite_config::sections::anthropic_capability_catalog::Settings as Budgets;
use betterlite_config::sections::anthropic_credentials::Settings as CredentialSettings;
use betterlite_config::sections::prompt_cache_accounting::{Raw, Settings, ttl_from_setting};
use betterlite_context::anthropic_catalog_lookup::candidates::CandidatePatterns;
use betterlite_core::api::messages_dispatch::MessagesPublicDispatch;
use betterlite_core::api::messages_dispatch::error::MessagesDispatchError;
use betterlite_core::api::messages_dispatch::records::MessagesDispatchInput;
use betterlite_core::api::messages_native_call::MessagesConfigSelector;
use betterlite_core::api::messages_native_call::records::MessagesNativeCallResult;
use betterlite_core::api::messages_native_call::seams::{
    McpExpansion, MessagesNativeCallSeams, NativeMessagesPort,
};
use betterlite_core::api::messages_reasoning_route::seams::{
    BridgeOutcome, BridgePolicy, BridgeRequest,
};
use betterlite_core::cost::completion::lookup::NoHfConfig;
use betterlite_core::responses_bridge::ModelInfoError;
use betterlite_models::catalog::{BundledCatalog, ModelCatalog, UnknownFields};
use betterlite_models::decisions::Json;
use betterlite_models::fireworks_catalog_metadata::Catalog;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_metadata_resolution::hf_config::{HF_CONFIG_BASE_URL, HfConfigClient};
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_provider::api::messages_native_prepare::anthropic_send::cache::CacheInjection;
use betterlite_provider::api::messages_native_prepare::anthropic_send::failure::{
    FailureContext, MessagesFailure,
};
use betterlite_provider::api::messages_native_prepare::anthropic_send::host::{
    ANTHROPIC, AnthropicMessagesHost,
};
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::SecretString;
use tokio::sync::Mutex as AsyncMutex;

use crate::completion::setup::outbound_client;

use super::convert::{MessagesAnswer, PromptCaching, SessionWire, answer_of, lend_credentials};
use super::error::SessionError;

mod tests;

// One Python messages session: the host every call of it sends with, its secret reader and the key it lends.
pub(crate) struct MessagesCore {
    pub(crate) host: AnthropicMessagesHost,
    pub(crate) secrets: LiveSecrets,
    pub(crate) use_bearer_for_custom_base: bool,
    // the key the session settings name, lent to a call whose payload carries none
    api_key: Option<SecretString>,
    pub(crate) prompt_caching: Settings,
}

pub(crate) fn cache_settings(
    wire: Option<&PromptCaching>,
    environment: &BTreeMap<String, String>,
) -> Result<Settings, SessionError> {
    wire.map_or_else(
        // A session built without Python settings starts from the gateway's environment defaults.
        || {
            Raw::default()
                .convert(environment)
                .map_err(SessionError::PromptCaching)
        },
        |caching| {
            Ok(Settings {
                enabled: caching.enabled,
                ttl: caching.ttl.as_deref().and_then(ttl_from_setting),
            })
        },
    )
}

impl MessagesCore {
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn build(settings: &str, lookup: SecretLookup) -> Result<Self, SessionError> {
        let wire: SessionWire = serde_json::from_str(settings)?;
        let environment = wire.environment.unwrap_or_else(process_environment);
        let client = outbound_client(&environment)?;
        let credentials = CredentialSettings::resolve_environment(&environment)?;
        let bytes = (BundledCatalog::default().asset)()?;
        let map = ModelCostMap::parse(&bytes)?;
        let source = Arc::new(serde_json::from_slice(&bytes).map_err(SessionError::CatalogJson)?);
        let catalog = ModelCatalog::parse(&bytes, UnknownFields::Reject).unwrap_or_default();
        let patterns = CandidatePatterns::new()?;
        Ok(Self {
            prompt_caching: cache_settings(wire.prompt_caching.as_ref(), &environment)?,
            secrets: LiveSecrets {
                lookup: Arc::new(lookup),
                environment: Arc::new(AsyncMutex::new(environment.clone())),
            },
            use_bearer_for_custom_base: credentials.use_bearer_for_custom_base,
            host: AnthropicMessagesHost {
                client,
                redactor: Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH)?,
                catalog: Arc::new(catalog),
                map: Arc::new(map),
                packaged: Arc::clone(&source),
                source,
                patterns: Arc::new(patterns),
                provider_catalog: Catalog::new(),
                environment,
                known_model_names: BTreeSet::new(),
                custom_providers: BTreeSet::new(),
                credentials: GlobalCredentials::default(),
                hf: HfConfigClient {
                    client: NoHfConfig,
                    base_url: HF_CONFIG_BASE_URL.to_owned(),
                },
                budgets: Budgets::default(),
            },
            api_key: wire.api_key,
        })
    }

    // anthropic_messages_handler: B1134's dispatcher answer, or the exception class it maps to.
    #[cfg_attr(test, mutants::skip)]
    pub(crate) async fn messages(&self, text: &str) -> Result<MessagesAnswer, MessagesFailure> {
        let mut input = serde_json::from_str::<MessagesDispatchInput>(text).map_err(|error| {
            MessagesFailure::plain(format!(
                "the call payload is not a messages request: {error}"
            ))
        })?;
        lend_credentials(&mut input, self.api_key.as_ref());
        let context = FailureContext {
            model: input
                .request
                .as_ref()
                .map_or("", |request| request.model.as_str()),
            provider: Some(ANTHROPIC),
            redactor: &self.host.redactor,
        };
        match self
            .dispatch_native(&input, self.prompt_caching, self)
            .await
        {
            Ok(outcome) => answer_of(outcome),
            Err(failure) => Err(context.dispatch(&failure)),
        }
    }

    #[cfg_attr(test, mutants::skip)]
    pub(crate) async fn dispatch_native<Port>(
        &self,
        input: &MessagesDispatchInput,
        caching: Settings,
        port: &Port,
    ) -> Result<MessagesNativeCallResult, MessagesDispatchError>
    where
        Port: NativeMessagesPort<()>,
    {
        let catalogs = CatalogSources {
            patterns: &self.host.patterns,
            runtime: &self.host.source,
            packaged: &self.host.packaged,
        };
        let keys = Mutex::new(ModelCostKeys::default());
        let cache = CacheInjection {
            host: &self.host,
            keys: &keys,
            settings: caching,
        };
        let seams = MessagesNativeCallSeams {
            selector: self,
            provider: &self.host,
            bridge: self,
            cache: &cache,
            mcp: self,
            catalogs: &catalogs,
        };
        MessagesPublicDispatch { native: &seams }
            .dispatch(input, port)
            .await
            .map(|dispatched| dispatched.outcome)
    }
}

// No deployment opts into the Responses bridge in a Python session, so its policy answers no mode.
impl BridgePolicy for MessagesCore {
    #[cfg_attr(test, mutants::skip)]
    fn bridge(&self, request: &BridgeRequest<'_>) -> Result<BridgeOutcome, ModelInfoError> {
        Ok(BridgeOutcome {
            mode: None,
            model: request.model.to_owned(),
        })
    }
}

// The litellm_proxy MCP gateway expands nothing.
impl McpExpansion for MessagesCore {
    #[cfg_attr(test, mutants::skip)]
    fn expands(&self, _tools: &[Json]) -> bool {
        false
    }
}

impl MessagesConfigSelector<()> for MessagesCore {
    #[cfg_attr(test, mutants::skip)]
    fn select(&self, provider: &str, _model: &str) -> Option<()> {
        (provider == ANTHROPIC).then_some(())
    }
}
