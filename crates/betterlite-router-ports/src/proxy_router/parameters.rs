use std::collections::BTreeSet;
use std::sync::{Arc, PoisonError, RwLock};

use betterlite_core::cost::completion::lookup::CatalogLookup as ModelCostLookup;
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::provider_model_sets::{ProviderModelSet as Set, ProviderModelSets};
use betterlite_models::resolution::inferred::inferred_provider;
use betterlite_models::resolution::{ResolutionContext, ResolutionError};
use betterlite_router::model_group_info::provider::ContextProviderResolver;
use betterlite_router::model_group_info::sources::{
    ProviderAnswer, ProviderFailure, ProviderRequest, ProviderResolver,
};

use super::construction::{INFERENCE, RouterCosts, add_provider_hint};
use super::router::InferredProvider;

// Use the catalog classifier for aliases too, including mode-dependent and normalized keys.
pub(super) fn remember_catalog(sets: &mut ProviderModelSets, catalog: &ModelCatalog) {
    sets.add_known_models(&alias_catalog(catalog));
    sets.add_known_models(catalog);
}

pub(super) fn alias_catalog(catalog: &ModelCatalog) -> ModelCatalog {
    // Bound per-alias copies by the longest slug recognized by ProviderModelSets.
    const MAX_PROVIDER_BYTES: usize = "fireworks_ai-embedding-models".len();
    let mut aliases = ModelCatalog::default();
    for (alias, key) in &catalog.lookup {
        if alias.as_str() != key.as_ref()
            && let Some(metadata) = catalog.metadata(alias)
            && metadata.provider.len() <= MAX_PROVIDER_BYTES
        {
            let entry = add_provider_hint(&mut aliases, alias, metadata.provider);
            entry.fields.metadata.mode = metadata.mode;
        }
    }
    aliases
}

pub(super) fn deployment_hint(catalog: &mut ModelCatalog, model: &str, sets: &ProviderModelSets) {
    let mut prefix = |set, name: &str, provider: &str| {
        if sets
            .sets
            .get(&set)
            .is_some_and(|members| members.contains(name))
        {
            // Bare inference reads entries directly. Prefix checks follow the metadata index.
            let prefix_entry = add_provider_hint(catalog, model, provider);
            name.clone_into(&mut prefix_entry.name);
            catalog.lookup.insert(name.to_owned(), Arc::from(model));
        }
    };
    if let Some(name) = model.strip_prefix("cohere/") {
        prefix(Set::CohereChat, name, "cohere_chat");
    } else if let Some(name) = model.strip_prefix("azure/") {
        prefix(Set::CohereChat, name, "cohere_chat");
        prefix(Set::MistralChat, &format!("mistral/{name}"), "mistral");
    } else if let Some(provider) = INFERENCE
        .iter()
        .find_map(|&(set, slug)| sets.sets.get(&set)?.contains(model).then_some(slug))
    {
        add_provider_hint(catalog, model, provider);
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
    pub inferred: &'view (dyn Fn(&str) -> Option<String> + Sync),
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
        if request.custom_llm_provider.is_none()
            && !request.model.contains('/')
            && self.costs.providers.contains_key(request.model)
            && let Some(provider) = (self.inferred)(request.model)
        {
            return Ok(ProviderAnswer {
                litellm_model: request.model.to_owned(),
                provider,
            });
        }
        let resolver = ContextProviderResolver {
            resolution: self.resolution,
        };
        resolver.resolve_provider(request)
    }
}

// litellm's inferred_provider behind the wildcard lookup's closure.
pub(super) fn inferred_names(
    lookup: Arc<ModelCostLookup>,
    cost_map: Arc<RwLock<Arc<RouterCosts>>>,
) -> InferredProvider {
    Box::new(move |model: &str| {
        let costs = cost_map.read().unwrap_or_else(PoisonError::into_inner);
        if let Some(answer) = costs.prefixes.resolve(model, None) {
            return Some(answer.provider);
        }
        let mut resolution = lookup.resolution(&costs.snapshot);
        let current = inferred_provider(model, &resolution);
        if let Some(&slug) = costs.providers.get(model) {
            let mut hints = ModelCatalog::default();
            add_provider_hint(&mut hints, model, slug);
            resolution.catalog = &hints;
            if let Some(provider) = inferred_provider(model, &resolution) {
                return Some(provider.slug().to_owned());
            }
        }
        current.map(|provider| provider.slug().to_owned())
    })
}
