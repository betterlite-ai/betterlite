use std::sync::Arc;

use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::model_registration::JsonObject;
use betterlite_sdk::router_generic::ports::GenericProviders;

use super::support::text_of;
use crate::router_source::RouterSource;

const REGISTRY_ONLY: [ProviderId; 8] = [
    ProviderId::Abliteration,
    ProviderId::Aihubmix,
    ProviderId::Crusoe,
    ProviderId::Empiriolabs,
    ProviderId::Gmi,
    ProviderId::Llamagate,
    ProviderId::Sarvam,
    ProviderId::Veniceai,
];

pub struct GenericProvidersAdapter {
    pub source: Arc<dyn RouterSource>,
}

impl GenericProviders for GenericProvidersAdapter {
    fn provider(&self, litellm_params: &JsonObject) -> Option<String> {
        let router = self.source.current().ok()?;
        if let Some(declared) = text_of(litellm_params, "custom_llm_provider")
            && !declared.is_empty()
        {
            return Some(declared.to_owned());
        }
        let model = text_of(litellm_params, "model").filter(|model| !model.is_empty())?;
        if let Some((prefix, _)) = model.split_once('/')
            && let Ok(provider) = prefix.parse::<ProviderId>()
            && !REGISTRY_ONLY.contains(&provider)
        {
            return Some(prefix.to_owned());
        }
        (router.inferred)(model)
    }
}
