use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::resolution::{
    ProviderIdentity, ResolutionError, ResolutionRequest, resolve,
};

use super::lookup;

const CORTECS: &str = "https://api.cortecs.ai/v1";

fn unprefixed(api_base: &str) -> ResolutionRequest<'_> {
    ResolutionRequest {
        model: "some-model",
        custom_llm_provider: None,
        api_base: Some(api_base),
        api_key: None,
    }
}

// LiteLLM's endpoint loop hands an unnamed openai-compatible base to the JSON provider whose base_url equals it.
#[test]
fn json_registry_every_provider_base_resolves_to_a_provider() {
    let lookup = lookup();
    let loaded = lookup.model_cost.load();
    let resolution = lookup.resolution(&loaded);
    let registry = JSONProviderRegistry::load();
    let unnamed: Vec<&str> = registry
        .providers
        .values()
        .map(|descriptor| descriptor.config.base_url.as_str())
        .filter(|base_url| {
            matches!(
                resolve(&unprefixed(base_url), &resolution),
                Err(ResolutionError::EndpointWithoutProvider { .. })
            )
        })
        .collect();
    assert!(!registry.providers.is_empty());
    assert_eq!(unnamed, Vec::<&str>::new());
}

#[test]
fn json_registry_cortecs_endpoint_answers_cortecs() {
    let lookup = lookup();
    let loaded = lookup.model_cost.load();
    let resolved = resolve(&unprefixed(CORTECS), &lookup.resolution(&loaded))
        .expect("the cortecs endpoint names its provider");
    assert_eq!(
        resolved.provider,
        ProviderIdentity::Known(ProviderId::Cortecs)
    );
    assert_eq!(resolved.model, "some-model");
    assert_eq!(resolved.api_base.as_deref(), Some(CORTECS));
}
