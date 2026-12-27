use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use betterlite_models::decisions::Json;
use betterlite_models::identity::declared::authenticating_provider;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::{ResolutionContext, ResolutionRequest, resolve};
use betterlite_models::source::{CatalogSnapshot, CatalogStore};
use betterlite_provider::identity::spend_proxy::{
    DeploymentIdentity, LITELLM_PROXY_PROVIDER, ProxySelection, use_litellm_proxy_by_default,
};
use betterlite_router::catalog_updates::catalog::CatalogHandle;
use betterlite_router::model_catalog_lookup::alias::AliasMap;
use betterlite_router::model_catalog_lookup::error::LookupError;
use betterlite_router::model_catalog_lookup::lookup::CatalogLookup;
use betterlite_router::routing_groups::index::RoutingGroupIndex;

// get_llm_provider's inputs, owned here because the resolution context borrows them for one call
#[derive(Clone, Default)]
pub struct ProviderResolution {
    // each resolution reads the map this store holds when the call starts
    pub model_cost: Arc<CatalogStore>,
    pub known_model_names: BTreeSet<String>,
    pub custom_providers: BTreeSet<String>,
    pub environment: BTreeMap<String, String>,
    pub registry: JSONProviderRegistry,
    pub policies: ProviderPolicies,
    pub globals: GlobalCredentials,
}

impl ProviderResolution {
    #[must_use]
    pub fn context<'call>(
        &'call self,
        snapshot: &'call CatalogSnapshot,
    ) -> ResolutionContext<'call> {
        ResolutionContext {
            catalog: snapshot.catalog.as_ref(),
            known_model_names: &self.known_model_names,
            custom_providers: &self.custom_providers,
            environment: &self.environment,
            registry: self.registry.clone(),
            policies: self.policies.clone(),
            globals: self.globals.clone(),
        }
    }
}

// the deployment catalog the proxy is serving now, and the switches get_llm_provider reads first
pub struct LiveDeployments {
    pub catalog: CatalogHandle,
    pub resolution: ProviderResolution,
    pub selection: ProxySelection,
}

// llm_router.get_deployment then get_llm_provider; a missing deployment and a failed resolution both answer none
pub trait DeploymentProviders: Send + Sync {
    fn provider_for(&self, model_id: &str) -> Result<Option<String>, LookupError>;
}

impl DeploymentProviders for LiveDeployments {
    fn provider_for(&self, model_id: &str) -> Result<Option<String>, LookupError> {
        let snapshot = self.catalog.load_full();
        let aliases = AliasMap::new();
        let routing_groups = RoutingGroupIndex::default();
        let inferred = |_model: &str| -> Option<String> { None };
        let lookup = CatalogLookup {
            catalog: snapshot.as_ref(),
            model_group_alias: &aliases,
            routing_groups: &routing_groups,
            inferred_provider: &inferred,
        };
        let Some(deployment) = lookup.get_deployment(model_id)? else {
            return Ok(None);
        };
        Ok(self.provider(&deployment.litellm_params))
    }
}

impl LiveDeployments {
    // the proxy switch first, then the OAuth providers' declared name, then B174's resolver with the deployment's api_base
    fn provider(&self, params: &JsonObject) -> Option<String> {
        let deployment = DeploymentIdentity::from_litellm_params(params);
        if use_litellm_proxy_by_default(self.selection, deployment.use_litellm_proxy) {
            return Some(LITELLM_PROXY_PROVIDER.to_owned());
        }
        let custom_llm_provider = deployment
            .custom_llm_provider
            .filter(|provider| !provider.is_empty());
        if let Some(declared) = authenticating_provider(Some(deployment.model), custom_llm_provider)
        {
            return Some(<&'static str>::from(declared).to_owned());
        }
        let request = ResolutionRequest {
            model: deployment.model,
            custom_llm_provider,
            api_base: api_base(params),
            api_key: None,
        };
        let snapshot = self.resolution.model_cost.load();
        let context = self.resolution.context(&snapshot);
        resolve(&request, &context)
            .ok()
            .map(|resolved| resolved.provider.slug().to_owned())
    }
}

fn api_base(params: &JsonObject) -> Option<&str> {
    match params.get("api_base") {
        Some(Json::Text(text)) => Some(text.as_str()),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => None,
    }
}
