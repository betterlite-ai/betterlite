use std::collections::BTreeSet;

use betterlite_models::catalog::ModelCatalog;
use betterlite_models::provider_model_sets::{ProviderModelSet as Set, ProviderModelSets};
use betterlite_models::resolution::{ResolutionContext, ResolutionError};
use betterlite_router::model_group_info::provider::ContextProviderResolver;
use betterlite_router::model_group_info::sources::{
    ProviderAnswer, ProviderFailure, ProviderRequest, ProviderResolver,
};

use super::construction::{INFERENCE, RouterCosts, add_provider_hint};

// Prefix classifiers use metadata through the alias index, independently of bare-name precedence.
pub(super) fn remember_catalog(sets: &mut ProviderModelSets, catalog: &ModelCatalog) {
    for (alias, key) in &catalog.lookup {
        if alias.as_str() == key.as_ref() {
            continue;
        }
        let set = match catalog.metadata(alias).map(|metadata| metadata.provider) {
            Some("cohere_chat") => Set::CohereChat,
            Some("mistral") => Set::MistralChat,
            _ => continue,
        };
        sets.sets.entry(set).or_default().insert(alias.clone());
    }
    sets.add_known_models(catalog);
}

pub(super) fn deployment_hint(catalog: &mut ModelCatalog, model: &str, sets: &ProviderModelSets) {
    // Preserve current rows for bare inference. The group resolver handles overlapping prefix memberships.
    let mut missing = |set, name: &str, provider: &str| {
        if catalog.lookup.contains_key(name) {
            return;
        }
        if sets
            .sets
            .get(&set)
            .is_some_and(|members| members.contains(name))
        {
            add_provider_hint(catalog, name, provider);
        }
    };
    if let Some(name) = model.strip_prefix("cohere/") {
        missing(Set::CohereChat, name, "cohere_chat");
        return;
    }
    if let Some(name) = model.strip_prefix("azure/") {
        missing(Set::CohereChat, name, "cohere_chat");
        missing(Set::MistralChat, &format!("mistral/{name}"), "mistral");
        return;
    }
    let provider = INFERENCE
        .iter()
        .find_map(|&(set, slug)| sets.sets.get(&set)?.contains(model).then_some(slug));
    if let Some(slug) = provider {
        add_provider_hint(catalog, model, slug);
    }
}

pub struct PrefixMemberships {
    pub cohere_chat: BTreeSet<String>,
    pub mistral_chat: BTreeSet<String>,
}

impl From<&ProviderModelSets> for PrefixMemberships {
    fn from(sets: &ProviderModelSets) -> Self {
        Self {
            cohere_chat: sets.sets.get(&Set::CohereChat).cloned().unwrap_or_default(),
            mistral_chat: sets
                .sets
                .get(&Set::MistralChat)
                .cloned()
                .unwrap_or_default(),
        }
    }
}

impl PrefixMemberships {
    pub(super) fn resolve(&self, model: &str, custom: Option<&str>) -> Option<ProviderAnswer> {
        if let Some(name) = model.strip_prefix("azure/")
            && (self.cohere_chat.contains(name)
                || self.mistral_chat.contains(&format!("mistral/{name}")))
        {
            return Some(ProviderAnswer {
                litellm_model: model.to_owned(),
                provider: "openai".to_owned(),
            });
        }
        let candidate = if custom == Some("cohere") && self.cohere_chat.contains(model) {
            model
        } else {
            model.strip_prefix("cohere/")?
        };
        self.cohere_chat
            .contains(candidate)
            .then(|| ProviderAnswer {
                litellm_model: candidate.to_owned(),
                provider: "cohere_chat".to_owned(),
            })
    }
}

pub struct GroupProviders<'view> {
    pub resolution: &'view ResolutionContext<'view>,
    pub costs: &'view RouterCosts,
}

impl ProviderResolver for GroupProviders<'_> {
    type Error = ResolutionError;

    fn resolve_provider(
        &self,
        request: &ProviderRequest<'_>,
    ) -> Result<ProviderAnswer, ProviderFailure<ResolutionError>> {
        if let Some(answer) = self
            .costs
            .prefixes
            .resolve(request.model, request.custom_llm_provider)
        {
            return Ok(answer);
        }
        let resolver = ContextProviderResolver {
            resolution: self.resolution,
        };
        resolver.resolve_provider(request)
    }
}
