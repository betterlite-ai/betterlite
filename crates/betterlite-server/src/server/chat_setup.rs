use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::tls::TlsPolicy;
use betterlite_config::types::{Config, ModelDeployment, RoutingStrategy};
use betterlite_core::mock::chat::response as mock_chat;
use betterlite_core::mock::embedding::response as mock_embedding;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::limits::TransportLimits;
use betterlite_http::proxy::pool::{ClientChoice, ClientPool};
use betterlite_models::catalog::{BundledCatalog, ModelCatalog};
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;
use betterlite_openai::chat::deployment::{
    ChatDeployment, OpenAiDefaults, Provider as DeploymentProvider,
};
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_openai::openai_base_config::CatalogCapabilities;
use betterlite_provider::aiohttp_openai_dispatch::{DEFAULT_AIOHTTP_BASE, complete_url};
use betterlite_provider::anthropic_dispatch::gateway::runtime::AnthropicBases;
use betterlite_provider::azure_dispatch::call::Composition;
use betterlite_provider::legacy_dispatch::Legacy;
use betterlite_provider::provider::Provider;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use rand::rngs::StdRng;
use secrecy::ExposeSecret as _;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use url::Url;

use anthropic_defaults::apply_anthropic_defaults;
use mock::mock_settings;
use uuid::Uuid;

use crate::state::azure_runtime;

// the error lives in server/error.rs to keep this file under the line limit; the re-export keeps the name here
pub(crate) use crate::server::error::ChatSetupError;

// reads certificate files, so it runs before the async runtime starts
pub fn chat_executor(
    config: &Config,
    environment: &BTreeMap<String, String>,
    random: StdRng,
) -> Result<ChatExecutor, ChatSetupError> {
    reject_other_strategies(config)?;
    let defaults = openai_defaults(config);
    // the bundled model cost map lets a deployment without a provider prefix resolve like LiteLLM's
    let catalog = BundledCatalog::default().get();
    let known_names = BTreeSet::new();
    let custom_providers = BTreeSet::new();
    let resolution = resolution_context(
        config,
        &catalog,
        environment,
        &known_names,
        &custom_providers,
    );
    let azure = Arc::new(azure_runtime::build(config));
    let mut deployments = chat_deployments(config, &defaults, &resolution, &azure)?;
    let mock = mock_settings(config, &mut deployments);
    Ok(ChatExecutor {
        vertex_dispatch_settings: config.sections.vertex_dispatch_settings(environment),
        // installed by the application builder once the process-wide credential state exists
        vertex_chat: None,
        client: outbound_client(config, environment, &deployments)?,
        deployments,
        // the model cost map is not loaded yet, so no model counts as a catalog model
        catalog: CatalogCapabilities {
            chat_models: BTreeSet::new(),
            text_models: BTreeSet::new(),
        },
        random: Mutex::new(random),
        clock: unix_seconds,
        next_id: Uuid::new_v4,
        mock,
        mock_chat,
        mock_embedding,
        redactor: Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH)?,
        bundled_catalog: catalog,
    })
}

fn openai_defaults(config: &Config) -> OpenAiDefaults {
    let sdk = &config.sections.resource_sdk_settings;
    OpenAiDefaults {
        request_timeout: config.litellm_settings.request_timeout,
        api_bases: [&sdk.api_base, &sdk.openai_base_url, &sdk.openai_api_base]
            .into_iter()
            .flatten()
            .cloned()
            .collect(),
        api_keys: [&sdk.api_key, &sdk.openai_key, &sdk.openai_api_key]
            .into_iter()
            .flatten()
            .cloned()
            .collect(),
        organization: sdk
            .organization
            .clone()
            .or_else(|| sdk.openai_organization.clone()),
        global_drop_params: config.sections.drop_params.policy.global_drop_params,
    }
}

fn resolution_context<'context>(
    config: &Config,
    catalog: &'context ModelCatalog,
    environment: &'context BTreeMap<String, String>,
    known_names: &'context BTreeSet<String>,
    custom_providers: &'context BTreeSet<String>,
) -> ResolutionContext<'context> {
    ResolutionContext {
        catalog,
        known_model_names: known_names,
        custom_providers,
        environment,
        registry: JSONProviderRegistry::load(),
        policies: ProviderPolicies::default(),
        globals: GlobalCredentials::from(config),
    }
}

// get_llm_provider runs once per deployment, with the custom_llm_provider its config entry declares
fn chat_deployments(
    config: &Config,
    defaults: &OpenAiDefaults,
    resolution: &ResolutionContext<'_>,
    azure: &Arc<Composition>,
) -> Result<Vec<ChatDeployment>, ChatSetupError> {
    let identity = &config.sections.provider_resolution;
    let bases = AnthropicBases::new(config);
    let mut resolved = Vec::new();
    for (index, deployment) in config.model_list.iter().enumerate() {
        let custom_llm_provider = identity.deployments.get(index).and_then(Option::as_deref);
        let mut chat =
            ChatDeployment::resolve_with(deployment, defaults, custom_llm_provider, resolution)?;
        chat.drop_policy = config
            .sections
            .drop_params
            .policy
            .deployments
            .get(index)
            .cloned()
            .unwrap_or_default();
        prefix_provider(&mut chat, custom_llm_provider);
        let provider = Provider::from_deployment(&chat, azure);
        if let Ok(Provider::Legacy(legacy)) = &provider {
            refuse_unbuilt_chain(&chat, deployment, *legacy)?;
        }
        if let Ok(Provider::Anthropic(adapter)) = &provider {
            apply_anthropic_defaults(&mut chat, deployment, &bases, adapter.surface)?;
        }
        if matches!(provider, Ok(Provider::AiohttpOpenAi(_))) {
            apply_aiohttp_defaults(&mut chat, deployment)?;
        }
        resolved.push(chat);
    }
    // The builder owns the only model-list zip; the returned pins fill the deployment seam by id.
    if let Ok(pinned) =
        vertex_embedding::pinned_deployments(&resolved, &config.sections.vertex_embedding_dispatch)
    {
        for chat in &mut resolved {
            let Some(pins) = pinned.get(&chat.model_id) else {
                continue;
            };
            chat.vertex_project = ["vertex_project", "vertex_ai_project"]
                .into_iter()
                .find_map(|name| pins.options.get(name).and_then(vertex_text));
            chat.vertex_location = ["vertex_location", "vertex_ai_location"]
                .into_iter()
                .find_map(|name| pins.options.get(name).and_then(vertex_text));
            chat.vertex_credentials = pins
                .credentials
                .iter()
                .find(|(name, _)| *name == "vertex_credentials")
                .or_else(|| {
                    pins.credentials
                        .iter()
                        .find(|(name, _)| *name == "vertex_ai_credentials")
                })
                .map(|(_, credentials)| {
                    secrecy::SecretString::from(vertex_credential_text(credentials))
                });
        }
    }
    Ok(resolved)
}

fn vertex_text(value: &betterlite_models::decisions::Json) -> Option<String> {
    if let betterlite_models::decisions::Json::Text(text) = value {
        return Some(text.clone());
    }
    None
}

fn vertex_credential_text(
    credentials: &betterlite_config::sections::vertex_credential_sources::credential_source::ConfiguredCredentials,
) -> String {
    use betterlite_config::sections::vertex_credential_sources::credential_source::ConfiguredCredentials;
    match credentials {
        ConfiguredCredentials::Text(text) => secrecy::ExposeSecret::expose_secret(text).to_owned(),
        ConfiguredCredentials::Source(source) => source.document(),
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

fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

fn reject_other_strategies(config: &Config) -> Result<(), ChatSetupError> {
    match config.router_settings.routing_strategy {
        Some(strategy) if strategy != RoutingStrategy::SimpleShuffle => {
            Err(ChatSetupError::RoutingStrategy { strategy })
        }
        Some(_) | None => Ok(()),
    }
}

fn outbound_client(
    config: &Config,
    environment: &BTreeMap<String, String>,
    deployments: &[ChatDeployment],
) -> Result<ProxiedClient, ChatSetupError> {
    let policy = Arc::new(ProxyPolicy::resolve(
        &config.litellm_settings.proxy_trust,
        environment,
    )?);
    // one entry for the default policy and one more for each deployment whose ssl_verify differs
    let capacity = deployments.len().saturating_add(1);
    let pool = ClientPool::new(capacity, TransportLimits::DEFAULT);
    let default_tls = TlsPolicy::resolve(config, environment, None)?;
    let network_mock = config.sections.openai_mock_transport.network_mock;
    let mut client = match pool.select(None, network_mock, &default_tls, &policy)? {
        ClientChoice::Supplied(client) | ClientChoice::Pooled(client) => client,
        ClientChoice::Mock => {
            let mut mocked = pool.client(&default_tls, &policy)?;
            mocked.network_mock = true;
            return Ok(mocked);
        }
    };
    let mut by_deployment = BTreeMap::new();
    for (resolved, entry) in deployments.iter().zip(&config.model_list) {
        let tls = TlsPolicy::resolve(config, environment, entry.litellm_params.ssl_verify)?;
        by_deployment.insert(resolved.model_id.clone(), pool.client(&tls, &policy)?);
    }
    client.deployments = Arc::new(by_deployment);
    Ok(client)
}

mod anthropic_defaults;
mod mock;
pub(crate) mod provider_call;
mod tests;
pub mod vertex_embedding;
