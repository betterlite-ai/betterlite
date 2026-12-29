use std::sync::{Arc, PoisonError, RwLock};

use betterlite_core::cost::completion::lookup::CatalogLookup as ModelCostLookup;
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::identity::provider_id::ProviderId;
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

fn member(sets: &ProviderModelSets, set: Set, model: &str) -> bool {
    sets.sets
        .get(&set)
        .is_some_and(|members| members.contains(model))
}

fn provider(sets: &ProviderModelSets, model: &str) -> Option<&'static str> {
    INFERENCE
        .iter()
        .find_map(|&(set, slug)| member(sets, set, model).then_some(slug))
}

pub(super) fn deployment_hint(catalog: &mut ModelCatalog, model: &str, sets: &ProviderModelSets) {
    if let Some(slug) = provider(sets, model) {
        add_provider_hint(catalog, model, slug);
    }
    // Cohere checks the lookup index. Azure can also check the independent Mistral set.
    let slug = if member(sets, Set::CohereChat, model) {
        "cohere_chat"
    } else if member(sets, Set::MistralChat, model) {
        "mistral"
    } else {
        return;
    };
    let key = format!("{slug}/{model}");
    let entry = add_provider_hint(catalog, &key, slug);
    model.clone_into(&mut entry.name);
    catalog.lookup.insert(model.to_owned(), Arc::from(key));
}

pub(super) fn azure_provider(sets: &ProviderModelSets, model: &str) -> Option<&'static str> {
    let name = model.strip_prefix("azure/")?;
    (member(sets, Set::CohereChat, name)
        || member(sets, Set::MistralChat, &format!("mistral/{name}")))
    .then_some("openai")
}

fn prefix_provider(
    sets: &ProviderModelSets,
    model: &str,
    custom: Option<&str>,
) -> Option<ProviderAnswer> {
    let chat = |name| member(sets, Set::CohereChat, name);
    if let Some(provider) = azure_provider(sets, model) {
        return Some(ProviderAnswer {
            litellm_model: model.to_owned(),
            provider: provider.to_owned(),
        });
    }
    let candidate = if custom == Some("cohere") && chat(model) {
        model
    } else {
        model.strip_prefix("cohere/")?
    };
    chat(candidate).then(|| ProviderAnswer {
        litellm_model: candidate.to_owned(),
        provider: "cohere_chat".to_owned(),
    })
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
        let sets = &self.costs.memberships;
        if let Some(answer) = prefix_provider(sets, request.model, request.custom_llm_provider) {
            return Ok(answer);
        }
        let declared = request.model.split_once('/').is_some_and(|(prefix, _)| {
            self.resolution.custom_providers.contains(prefix)
                || prefix.parse::<ProviderId>().is_ok()
        });
        if request.custom_llm_provider.is_none()
            && !declared
            && provider(sets, request.model).is_some()
            && let Some(inferred) = (self.inferred)(request.model)
        {
            return Ok(ProviderAnswer {
                litellm_model: request.model.to_owned(),
                provider: inferred,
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
        if let Some(answer) = prefix_provider(&costs.memberships, model, None) {
            return Some(answer.provider);
        }
        let mut resolution = lookup.resolution(&costs.snapshot);
        let current = inferred_provider(model, &resolution);
        if let Some(slug) = provider(&costs.memberships, model)
            && current.as_ref().is_none_or(|found| found.slug() != slug)
        {
            let mut hints = ModelCatalog::default();
            add_provider_hint(&mut hints, model, slug);
            resolution.catalog = &hints;
            if let Some(found) = inferred_provider(model, &resolution) {
                return Some(found.slug().to_owned());
            }
        }
        current.map(|provider| provider.slug().to_owned())
    })
}
