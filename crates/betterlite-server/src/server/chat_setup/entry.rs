use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use betterlite_config::loader::ConfigError;
use betterlite_config::sections::Section as _;
use betterlite_config::sections::deployment_request_params::{self, DeploymentRequestParams};
use betterlite_config::sections::drop_params::{self, DeploymentDropPolicy};
use betterlite_config::sections::provider_resolution;
use betterlite_config::types::{Config, ModelDeployment};
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;
use betterlite_openai::chat::deployment::{
    ChatDeployment, OpenAiDefaults, Provider as DeploymentProvider,
};
use betterlite_provider::aiohttp_openai_dispatch::{DEFAULT_AIOHTTP_BASE, complete_url};
use betterlite_provider::anthropic_dispatch::gateway::runtime::AnthropicBases;
use betterlite_provider::azure_dispatch::call::Composition;
use betterlite_provider::legacy_dispatch::Legacy;
use betterlite_provider::provider::Provider;
use secrecy::ExposeSecret as _;
use serde::Serialize;
use thiserror::Error;
use url::Url;

use super::anthropic_defaults::apply_anthropic_defaults;
use super::{openai_defaults, resolution_context};
use crate::server::error::ChatSetupError;

mod tests;

// what resolving one model_list entry reads besides the entry itself
pub(crate) struct EntryInputs<'inputs> {
    pub(crate) defaults: &'inputs OpenAiDefaults,
    pub(crate) resolution: &'inputs ResolutionContext<'inputs>,
    pub(crate) azure: &'inputs Arc<Composition>,
    pub(crate) bases: &'inputs AnthropicBases,
}

// the entry's custom_llm_provider, drop policy and request params, which the config sections keep by model_list index
pub(crate) struct EntrySections {
    pub(crate) custom_llm_provider: Option<String>,
    pub(crate) drop_policy: DeploymentDropPolicy,
    pub(crate) request_params: DeploymentRequestParams,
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
    pub(crate) fn of_config(config: &Config, index: usize) -> Self {
        let sections = &config.sections;
        let identity = &sections.provider_resolution.deployments;
        let drop_policies = &sections.drop_params.policy.deployments;
        let request_parameters = &sections.deployment_request_params.deployments;
        Self {
            custom_llm_provider: identity.get(index).cloned().flatten(),
            drop_policy: drop_policies.get(index).cloned().unwrap_or_default(),
            request_params: request_parameters.get(index).cloned().unwrap_or_default(),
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
        let custom_llm_provider = identity
            .convert(environment)?
            .deployments
            .into_iter()
            .next();
        let drop_policies = drops.convert(environment)?.policy.deployments;
        let request_params = parameters
            .convert(environment)?
            .deployments
            .into_iter()
            .next();
        Ok(Self {
            custom_llm_provider: custom_llm_provider.flatten(),
            drop_policy: drop_policies.first().cloned().unwrap_or_default(),
            request_params: request_params.unwrap_or_default(),
        })
    }
}

// get_llm_provider runs once per deployment, with the custom_llm_provider its entry declares
pub(crate) fn resolve_entry(
    inputs: &EntryInputs<'_>,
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
    prefix_provider(&mut chat, custom_llm_provider);
    let provider = Provider::from_deployment(&chat, inputs.azure);
    if let Ok(Provider::Legacy(legacy)) = &provider {
        refuse_unbuilt_chain(&chat, deployment, *legacy)?;
    }
    if let Ok(Provider::Anthropic(adapter)) = &provider {
        apply_anthropic_defaults(&mut chat, deployment, inputs.bases, adapter.surface)?;
    }
    if matches!(provider, Ok(Provider::AiohttpOpenAi(_))) {
        apply_aiohttp_defaults(&mut chat, deployment)?;
    }
    Ok(chat)
}

// the startup inputs a row the router gained after startup resolves with, kept for the router's chat target
pub(crate) struct RowInputs {
    pub(crate) defaults: OpenAiDefaults,
    pub(crate) globals: GlobalCredentials,
    pub(crate) environment: BTreeMap<String, String>,
    pub(crate) catalog: Arc<ModelCatalog>,
    pub(crate) azure: Arc<Composition>,
    pub(crate) bases: AnthropicBases,
}

impl RowInputs {
    pub(crate) fn new(
        config: &Config,
        environment: BTreeMap<String, String>,
        catalog: Arc<ModelCatalog>,
        azure: Arc<Composition>,
    ) -> Self {
        Self {
            defaults: openai_defaults(config),
            globals: GlobalCredentials::from(config),
            environment,
            catalog,
            azure,
            bases: AnthropicBases::new(config),
        }
    }

    pub(crate) fn resolve(
        &self,
        deployment: &ModelDeployment,
        litellm_params: &JsonObject,
    ) -> Result<ChatDeployment, RowError> {
        let sections = EntrySections::of_row(litellm_params, &self.environment)?;
        let known_names = BTreeSet::new();
        let custom_providers = BTreeSet::new();
        let resolution = resolution_context(
            self.globals.clone(),
            &self.catalog,
            &self.environment,
            &known_names,
            &custom_providers,
        );
        let inputs = EntryInputs {
            defaults: &self.defaults,
            resolution: &resolution,
            azure: &self.azure,
            bases: &self.bases,
        };
        Ok(resolve_entry(&inputs, deployment, sections)?)
    }
}

// B10006 adds the process-wide chains these three providers fall back to, so until then a deployment needs its own values
fn refuse_unbuilt_chain(
    resolved: &ChatDeployment,
    deployment: &ModelDeployment,
    legacy: Legacy,
) -> Result<(), ChatSetupError> {
    let params = &deployment.litellm_params;
    let key_missing = params
        .api_key
        .as_ref()
        .is_none_or(|key| key.expose_secret().is_empty());
    let base_missing = params.api_base.as_deref().is_none_or(str::is_empty);
    let field = match legacy {
        Legacy::AlephAlpha | Legacy::LitellmProxy if key_missing => "api_key",
        Legacy::AlephAlpha | Legacy::LitellmProxy | Legacy::Custom if base_missing => "api_base",
        Legacy::AlephAlpha | Legacy::LitellmProxy | Legacy::Custom => return Ok(()),
    };
    Err(ChatSetupError::UnbuiltChain {
        model_name: resolved.model_group.clone(),
        provider: legacy.slug(),
        field,
    })
}

// the resolver keeps only the model, so the provider LiteLLM took from custom_llm_provider goes back on as a prefix
fn prefix_provider(resolved: &mut ChatDeployment, custom_llm_provider: Option<&str>) {
    if let (Some(slug), DeploymentProvider::Unsupported { model }) =
        (custom_llm_provider, &mut resolved.provider)
        && !model.starts_with(&format!("{slug}/"))
    {
        *model = format!("{slug}/{model}");
    }
}

// the aiohttp transformation defaults to the bare OpenAI host and appends /chat/completions itself (B010's deviation)
fn apply_aiohttp_defaults(
    resolved: &mut ChatDeployment,
    deployment: &ModelDeployment,
) -> Result<(), ChatSetupError> {
    let base = deployment
        .litellm_params
        .api_base
        .as_deref()
        .unwrap_or(DEFAULT_AIOHTTP_BASE);
    resolved.endpoint =
        Url::parse(&complete_url(base)).map_err(|source| ChatSetupError::AiohttpBase {
            model_name: resolved.model_group.clone(),
            source,
        })?;
    base.clone_into(&mut resolved.api_base);
    Ok(())
}
