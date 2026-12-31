use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use betterlite_config::loader::ConfigError;
use betterlite_config::sections::Section as _;
use betterlite_config::sections::anthropic_credentials::Settings as Credentials;
use betterlite_config::sections::deployment_request_params::{self, DeploymentRequestParams};
use betterlite_config::sections::drop_params::{self, DeploymentDropPolicy};
use betterlite_config::sections::mock_response::Settings as Mocks;
use betterlite_config::sections::{provider_resolution, xai_oauth_settings};
use betterlite_config::tls::{TlsPolicy, TlsPolicyError};
use betterlite_config::types::{Config, ModelDeployment};
use betterlite_http::proxy::{limits::TransportLimits, pool::ClientPool};
use betterlite_models::decisions::Json;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::provider_defaults_a::environment::EnvironmentLookup;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;
use betterlite_models::source::{CatalogSnapshot, CatalogStore};
use betterlite_openai::chat::deployment::openai_chain::DeploymentContext;
use betterlite_openai::chat::deployment::{
    ChatDeployment, OpenAiDefaults, Provider as DeploymentProvider,
};
use betterlite_provider::anthropic_dispatch::gateway::runtime::AnthropicBases;
use betterlite_provider::azure_dispatch::call::Composition;
use betterlite_provider::provider::Provider;
use betterlite_sdk::call_wrapper::error::CallError;
use serde::Serialize;
use thiserror::Error;

use super::anthropic_defaults::apply_anthropic_defaults;
use super::{apply_aiohttp_defaults, custom_providers, openai_defaults};
use crate::server::error::ChatSetupError;

// what resolving one model_list entry reads besides the entry itself
pub(crate) struct EntryInputs<'inputs, C> {
    pub(crate) defaults: &'inputs OpenAiDefaults,
    pub(crate) resolution: &'inputs C,
    pub(crate) azure: &'inputs Arc<Composition>,
    pub(crate) bases: &'inputs AnthropicBases,
    // the load-time anthropic section an Anthropic row's startup endpoint resolves with
    pub(crate) credentials: &'inputs Credentials,
}

// the config sections keep these settings by model_list index
#[derive(Clone)]
pub(crate) struct EntrySections {
    pub(crate) custom_llm_provider: Option<String>,
    drop_policy: DeploymentDropPolicy,
    request_params: DeploymentRequestParams,
    base_model: Option<Json>,
    pub(crate) use_xai_oauth: bool,
}

#[derive(Debug, Error)]
pub(crate) enum RowError {
    #[error("the deployment's litellm_params cannot be read: {0}")]
    Encode(#[from] serde_json::Error),
    #[error(transparent)]
    Section(Box<ConfigError>),
    #[error(transparent)]
    Setup(Box<ChatSetupError>),
}

impl From<ConfigError> for RowError {
    fn from(error: ConfigError) -> Self {
        Self::Section(Box::new(error))
    }
}

impl From<ChatSetupError> for RowError {
    fn from(error: ChatSetupError) -> Self {
        Self::Setup(Box::new(error))
    }
}

// a row's litellm_params as the one model_list entry of a config document, so each section parses it as it parses a file
#[derive(Serialize)]
struct RowDocument<'row> {
    model_list: [RowEntry<'row>; 1],
}

#[derive(Serialize)]
struct RowEntry<'row> {
    litellm_params: &'row JsonObject,
}

impl EntrySections {
    pub(super) fn of_config(config: &Config, index: usize) -> Self {
        let sections = &config.sections;
        let identity = &sections.provider_resolution.deployments;
        let drop_policies = &sections.drop_params.policy.deployments;
        let request_parameters = &sections.deployment_request_params.deployments;
        let pins = sections.vertex_embedding_dispatch.deployments.get(index);
        let info = sections.model_info_v1.deployments.get(index);
        let direct = pins.and_then(|row| row.0.get("base_model"));
        let configured = direct.filter(|value| **value != Json::Null).cloned();
        Self {
            custom_llm_provider: identity.get(index).cloned().flatten(),
            drop_policy: drop_policies.get(index).cloned().unwrap_or_default(),
            request_params: request_parameters.get(index).cloned().unwrap_or_default(),
            base_model: configured.or_else(|| info?.base_model.clone().map(Json::Text)),
            use_xai_oauth: sections.xai_oauth_settings.deployments.get(index) == Some(&true),
        }
    }

    // a row outside config.model_list (the database sync, the read-through) has no index into those sections
    pub(crate) fn of_row(
        litellm_params: &JsonObject,
        environment: &BTreeMap<String, String>,
    ) -> Result<Self, RowError> {
        let document = serde_json::to_string(&RowDocument {
            model_list: [RowEntry { litellm_params }],
        })?;
        let (identity, _) = provider_resolution::Raw::parse(&document)?;
        let (drops, _) = drop_params::Raw::parse(&document)?;
        let (parameters, _) = deployment_request_params::Raw::parse(&document)?;
        let (oauth, _) = xai_oauth_settings::Raw::parse(&document)?;
        let providers = identity.convert(environment)?.deployments;
        let drop_policies = drops.convert(environment)?.policy.deployments;
        let requests = parameters.convert(environment)?.deployments;
        Ok(Self {
            custom_llm_provider: providers.into_iter().next().flatten(),
            drop_policy: drop_policies.first().cloned().unwrap_or_default(),
            request_params: requests.into_iter().next().unwrap_or_default(),
            base_model: litellm_params.get("base_model").cloned(),
            use_xai_oauth: oauth.convert(environment)?.deployments.first() == Some(&true),
        })
    }
}

// get_llm_provider runs once per deployment, with the custom_llm_provider its entry declares
pub(super) fn resolve_entry<C: DeploymentContext>(
    inputs: &EntryInputs<'_, C>,
    deployment: &ModelDeployment,
    sections: EntrySections,
) -> Result<ChatDeployment, ChatSetupError> {
    let custom_llm_provider = sections.custom_llm_provider.as_deref();
    let mut chat = ChatDeployment::resolve_with(
        deployment,
        inputs.defaults,
        custom_llm_provider,
        inputs.resolution,
    )?;
    chat.drop_policy = sections.drop_policy;
    chat.request_params = sections.request_params;
    chat.base_model = sections.base_model;
    prefix_provider(&mut chat, custom_llm_provider);
    let provider = Provider::from_deployment(&chat, inputs.azure);
    if let Ok(Provider::Anthropic(adapter)) = &provider {
        apply_anthropic_defaults(
            &mut chat,
            deployment,
            inputs.bases,
            inputs.credentials,
            adapter.surface,
        )?;
    }
    if matches!(provider, Ok(Provider::AiohttpOpenAi(_))) {
        let environment = inputs.resolution.environment();
        apply_aiohttp_defaults(&mut chat, deployment, inputs.defaults, environment)?;
    }
    chat.use_xai_oauth = sections.use_xai_oauth && matches!(provider, Ok(Provider::XaiMistral(_)));
    Ok(chat)
}

// the startup inputs a row the router gained after startup resolves with, kept for the router's chat target
#[derive(Clone)]
pub(crate) struct RowInputs {
    pub(crate) startup: Arc<[(ModelDeployment, EntrySections)]>,
    pub(crate) prepared: Option<Result<ChatDeployment, CallError>>,
    pub(crate) mocks: Arc<Mocks>,
    pub(crate) verification: Arc<[Option<bool>]>,
    pub(crate) overrides: [Result<TlsPolicy, Arc<TlsPolicyError>>; 2],
    pub(crate) pool: Arc<ClientPool>,
    pub(crate) defaults: OpenAiDefaults,
    pub(crate) globals: GlobalCredentials,
    pub(crate) environment: BTreeMap<String, String>,
    pub(crate) model_cost: Arc<CatalogStore>,
    providers: BTreeSet<String>,
    registry: Arc<JSONProviderRegistry>,
    azure: Arc<Composition>,
    bases: Arc<AnthropicBases>,
    credentials: Arc<Credentials>,
}

impl RowInputs {
    pub(crate) fn new(
        config: &Config,
        environment: BTreeMap<String, String>,
        model_cost: Arc<CatalogStore>,
        azure: Arc<Composition>,
    ) -> Self {
        let overrides = [false, true]
            .map(|flag| TlsPolicy::resolve(config, &environment, Some(flag)).map_err(Arc::new));
        let rows = config.model_list.iter().cloned().enumerate();
        Self {
            startup: rows
                .map(|(index, row)| (row, EntrySections::of_config(config, index)))
                .collect(),
            prepared: None,
            mocks: Arc::new(config.sections.mock_response.clone()),
            verification: config
                .model_list
                .iter()
                .map(|row| row.litellm_params.ssl_verify)
                .collect(),
            pool: Arc::new(ClientPool::new(overrides.len(), TransportLimits::DEFAULT)),
            overrides,
            defaults: openai_defaults(config),
            globals: GlobalCredentials::from(config),
            environment,
            model_cost,
            providers: custom_providers(config),
            registry: Arc::new(JSONProviderRegistry::load()),
            azure,
            bases: Arc::new(AnthropicBases::new(config)),
            credentials: Arc::new(config.sections.anthropic_credentials.clone()),
        }
    }

    pub(crate) fn with_context<T, F>(&self, lookup: F) -> T
    where
        F: FnOnce(&ResolutionContext<'_>) -> T,
    {
        let snapshot = self.model_cost.load();
        let names = BTreeSet::new();
        lookup(&self.context(&snapshot, &names, &self.environment))
    }

    fn context<'call, E: ?Sized>(
        &'call self,
        snapshot: &'call Arc<CatalogSnapshot>,
        names: &'call BTreeSet<String>,
        environment: &'call E,
    ) -> ResolutionContext<'call, E> {
        ResolutionContext {
            catalog: &snapshot.catalog,
            known_model_names: names,
            custom_providers: &self.providers,
            environment,
            registry: self.registry.as_ref().clone(),
            policies: ProviderPolicies::from(self.model_cost.model_sets(snapshot)),
            globals: self.globals.clone(),
        }
    }

    pub(crate) fn resolve(
        &self,
        deployment: &ModelDeployment,
        litellm_params: &JsonObject,
    ) -> Result<ChatDeployment, RowError> {
        self.with_context(|context| {
            let sections = EntrySections::of_row(litellm_params, &self.environment)?;
            self.resolve_sections(deployment, sections, context)
        })
    }

    pub(crate) fn resolve_in(
        &self,
        deployment: &ModelDeployment,
        sections: EntrySections,
        environment: &dyn EnvironmentLookup,
    ) -> Result<ChatDeployment, RowError> {
        let snapshot = self.model_cost.load();
        let names = BTreeSet::new();
        let context = self.context(&snapshot, &names, environment);
        self.resolve_sections(deployment, sections, &context)
    }

    fn resolve_sections<C: DeploymentContext>(
        &self,
        deployment: &ModelDeployment,
        sections: EntrySections,
        resolution: &C,
    ) -> Result<ChatDeployment, RowError> {
        let inputs = EntryInputs {
            defaults: &self.defaults,
            resolution,
            azure: &self.azure,
            bases: &self.bases,
            credentials: &self.credentials,
        };
        Ok(resolve_entry(&inputs, deployment, sections)?)
    }
}

// the resolver keeps only the model, so the provider LiteLLM took from custom_llm_provider goes back on as a prefix
fn prefix_provider(resolved: &mut ChatDeployment, custom_llm_provider: Option<&str>) {
    if let (Some(slug), DeploymentProvider::Unsupported { model }) =
        (custom_llm_provider, &mut resolved.provider)
        && !slug.is_empty()
        && !model.starts_with(&format!("{slug}/"))
        && *model == resolved.litellm_model
    {
        *model = format!("{slug}/{model}");
    }
}
