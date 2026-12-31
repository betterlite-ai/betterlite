use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::{Config, ProxyTrust};
use betterlite_core::dispatch::log::TracingCallLog;
use betterlite_core::dispatch::{Dispatch, NoRules};
use betterlite_core::environment_validation::probe::check_valid_key;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::catalog::{BundledCatalog, ModelCatalog};
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::{ResolutionContext, ResolutionRequest, ResolvedModel, resolve};
use betterlite_models::source::{CatalogProvenance, CatalogSnapshot, CatalogStore};
use betterlite_openai::chat::{
    MockSettings,
    deployment::{ChatDeployment, OpenAiDefaults},
};
use betterlite_openai::openai_base_config::CatalogCapabilities;
use betterlite_openai::text_completion_execution::catalog::CompletionCatalog;
use betterlite_provider::anthropic_dispatch::gateway::runtime::{
    AnthropicRuntime, CapabilityCatalogs, RuntimeCatalogs, beta_config,
};
use betterlite_provider::azure_dispatch::call::Composition;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_sdk::completion_call::bridge_facts::ModelBridgeFacts;
use betterlite_sdk::completion_call::ports::{NoFoundryRules, NoMcpLoop};
use betterlite_sdk::completion_call::probe::CompletionProbe;
use betterlite_sdk::completion_call::target::CompletionTarget;
use betterlite_sdk::completion_request::args::CompletionSettings;
use betterlite_sdk::completion_request::ports::CompletionPorts;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::runtime::Runtime;
use tokio::sync::Mutex as AsyncMutex;

use super::calls::Calls;
use super::ports::{Clock, Ports};
use crate::provider_selection::{PROVIDERS, ProviderId};
use crate::setup_wizard::KeyCheck;
use crate::setup_wizard::config::{Environment, build_config};

pub struct NativeCheck {
    pub environment: BTreeMap<String, String>,
    pub runtime: Runtime,
}
impl KeyCheck for NativeCheck {
    fn check(&self, model: &str, api_key: &str) -> bool {
        let key = SecretString::from(api_key);
        self.runtime
            .block_on(self.check_key(model, &key))
            .unwrap_or(false)
    }
}
impl NativeCheck {
    fn configured(
        &self,
        model: &str,
        key: &SecretString,
    ) -> Option<(Config, BTreeMap<String, String>, ProviderId)> {
        let provider = PROVIDERS
            .iter()
            .find(|provider| provider.test_model == Some(model))?;
        let mut environment = self.environment.clone();
        let name = provider.env_key?;
        environment.insert(name.to_owned(), key.expose_secret().to_owned());
        let source = build_config(
            &[provider],
            &Environment::from([(name.to_owned(), key.clone())]),
            &SecretString::from(""),
        );
        let config = ConfigLoader {
            lookup: environment.clone(),
        }
        .load(&source)
        .ok()?;
        Some((config, environment, provider.id))
    }
    async fn check_key(&self, model: &str, key: &SecretString) -> Option<bool> {
        let (config, environment, provider) = self.configured(model, key)?;
        let snapshot = Arc::new(CatalogSnapshot::bundled(
            &mut BundledCatalog::default(),
            CatalogProvenance::default(),
        ));
        let (deployment, resolved) = deployment(&config, &environment, &snapshot.catalog, model)?;
        let calls = calls(&config, environment, snapshot, provider)?;
        let client = calls.client.clone();
        let ports = Ports { resolved };
        let bridge = ModelBridgeFacts {
            facts: &ports,
            foundry: &NoFoundryRules,
            openai: config.sections.openai_credentials.clone(),
            litellm_api_base: None,
        };
        let target = target(&ports, &bridge, calls, deployment)?;
        let probe = CompletionProbe {
            client: &client,
            completion: &target,
            api_base: None,
            api_key: Some(key.clone()),
            timeout: Duration::from_secs(30),
        };
        Some(check_valid_key(&probe, model, key).await)
    }
}
fn calls(
    config: &Config,
    environment: BTreeMap<String, String>,
    snapshot: Arc<CatalogSnapshot>,
    provider: ProviderId,
) -> Option<Calls> {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &environment).ok()?;
    let client = ProxiedClient::outbound(&Arc::new(policy)).ok()?;
    let completion_catalog = CompletionCatalog::new(&snapshot.catalog);
    let anthropic = if provider == ProviderId::Anthropic {
        // the wizard has no secret manager, so every name reads the map it already holds
        let secrets = LiveSecrets {
            lookup: Arc::new(SecretLookup::environment_only()),
            environment: Arc::new(AsyncMutex::new(environment.clone())),
        };
        let capabilities = Arc::new(CapabilityCatalogs::from(snapshot.cost_map.as_ref()));
        Some(Arc::new(
            AnthropicRuntime::new(
                config,
                &client,
                RuntimeCatalogs {
                    model_cost: Arc::new(CatalogStore::from(snapshot)),
                    capabilities,
                },
                Arc::new(beta_config(config, &client)),
                secrets,
            )
            .ok()?,
        ))
    } else {
        None
    };
    let calls = Calls {
        client,
        composition: Arc::new(Composition::from_environment(environment)),
        anthropic,
        catalog: CatalogCapabilities {
            chat_models: completion_catalog.chat_models,
            text_models: completion_catalog.text_models,
        },
    };
    Some(calls)
}
fn target<'ports>(
    ports: &'ports Ports,
    bridge: &'ports ModelBridgeFacts<'ports, NoFoundryRules>,
    calls: Calls,
    deployment: ChatDeployment,
) -> Option<CompletionTarget<'ports>> {
    let stream_bytes = calls.client.limits.body_bytes;
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).ok()?;
    Some(CompletionTarget {
        settings: CompletionSettings::default(),
        ports: CompletionPorts {
            model_metadata: ports,
            prompt: ports,
            bridge,
            pricing: ports,
            logging: ports,
            timeout: ports,
        },
        dispatch: Arc::new(Dispatch::new(
            vec![deployment],
            Arc::new(NoRules),
            Arc::new(TracingCallLog),
        )),
        calls: Arc::new(calls),
        mock: MockSettings::default(),
        ids: Arc::new(Clock {
            started: Instant::now(),
        }),
        clock: Arc::new(Clock {
            started: Instant::now(),
        }),
        redactor,
        mcp: &NoMcpLoop,
        sleeper: ports,
        stream_bytes,
    })
}

fn deployment(
    config: &Config,
    environment: &BTreeMap<String, String>,
    catalog: &ModelCatalog,
    model: &str,
) -> Option<(ChatDeployment, ResolvedModel)> {
    let mut declared = config
        .model_list
        .iter()
        .find(|entry| entry.litellm_params.model.as_deref() == Some(model))?
        .clone();
    let names = BTreeSet::new();
    let context = ResolutionContext {
        catalog,
        known_model_names: &names,
        custom_providers: &names,
        environment,
        registry: JSONProviderRegistry::load(),
        policies: ProviderPolicies::default(),
        globals: GlobalCredentials::default(),
    };
    let request = ResolutionRequest {
        model,
        custom_llm_provider: None,
        api_base: None,
        api_key: declared.litellm_params.api_key.as_ref(),
    };
    let resolved = resolve(&request, &context).ok()?;
    declared.litellm_params.model =
        Some(format!("{}/{}", resolved.provider.slug(), resolved.model));
    declared.model_info.id = Some(resolved.model.clone());
    let credentials = &config.sections.openai_credentials;
    let defaults = OpenAiDefaults {
        request_timeout: Some(30.0_f64),
        api_bases: vec![credentials.api_base.clone()],
        api_keys: Vec::new(),
        organization: credentials.organization.clone(),
        global_drop_params: false,
    };
    let chat = ChatDeployment::resolve_with(&declared, &defaults, None, &context).ok()?;
    Some((chat, resolved))
}
