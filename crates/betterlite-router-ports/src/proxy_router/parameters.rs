use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_models::catalog::{CatalogEntry, ModelCatalog};
use betterlite_models::catalog_generalizations::{CatalogGeneralizations, RoutingRule};
use betterlite_models::decisions::Json;
use betterlite_models::entry::ModelFields;
use betterlite_models::model_registration::{JsonObject, ModelRegistry};
use betterlite_models::price_fields::PriceFields;
use betterlite_models::provider_model_sets::ProviderModelSet as Set;
use betterlite_models::resolution::ResolutionContext;
use betterlite_models::source::CatalogSnapshot;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use serde_json::value::RawValue;

use super::model_info::RouterMetadata;
use super::router::ProxyRouter;
use super::{Memberships, memberships};

// Inference order matters across reloads. Only marked providers also learn from register_model.
const INFERENCE: &[(Set, &str, bool)] = &[
    (Set::OpenAiChatCompletion, "openai", true),
    (Set::OpenAiTextCompletion, "text-completion-openai", true),
    (Set::Anthropic, "anthropic", true),
    (Set::Cohere, "cohere", true),
    (Set::CohereChat, "cohere_chat", false),
    (Set::Openrouter, "openrouter", true),
    (Set::VertexChat, "vertex_ai-chat-models", true),
    (Set::VertexCodeChat, "vertex_ai-code-chat-models", true),
    (Set::VertexLanguage, "vertex_ai-language-models", false),
    (Set::VertexText, "vertex_ai-text-models", true),
    (Set::VertexCodeText, "vertex_ai-code-text-models", true),
    (Set::VertexEmbedding, "vertex_ai-embedding-models", false),
    (Set::VertexVision, "vertex_ai-vision-models", false),
    (Set::VertexAiImage, "vertex_ai-image-models", false),
    (Set::VertexAiVideo, "vertex_ai-video-models", false),
    (Set::Ai21, "ai21", true),
    (Set::Ai21Chat, "ai21", true),
    (Set::AlephAlpha, "aleph_alpha", true),
    (Set::NlpCloud, "nlp_cloud", true),
    (Set::Bedrock, "bedrock", true),
    (Set::BedrockConverse, "bedrock_converse", false),
    (Set::Watsonx, "watsonx", false),
    (Set::Empower, "empower", false),
    (Set::GradientAi, "gradient_ai", false),
];

pub(super) fn hosted(model: &str, declared: Option<&str>) -> bool {
    let provider = declared.or_else(|| model.split_once('/').map(|(prefix, _)| prefix));
    let platforms = ["perplexity", "groq", "fireworks_ai", "together_ai"];
    provider.is_some_and(|name| platforms.contains(&name))
}

// A replay resolves hosted models over the new snapshot and every other model over its learned memberships.
pub(super) struct Replay<'call> {
    pub(super) router: &'call ProxyRouter,
    pub(super) snapshot: &'call CatalogSnapshot,
    pub(super) providers: ModelCatalog,
}

impl<'call> Replay<'call> {
    pub(super) fn new(
        router: &'call ProxyRouter,
        snapshot: &'call CatalogSnapshot,
        registry: &ModelRegistry,
        catalog: &DeploymentCatalog,
    ) -> Self {
        let mut view = Self {
            router,
            snapshot,
            providers: ModelCatalog::default(),
        };
        view.learn(registry, catalog);
        view
    }

    pub(super) fn resolution(&self, model: &str, declared: Option<&str>) -> ResolutionContext<'_> {
        let mut context = self.router.lookup.resolution(self.snapshot);
        if !hosted(model, declared) {
            context.catalog = &self.providers;
        }
        context
    }

    pub(super) fn learn(&mut self, registry: &ModelRegistry, catalog: &DeploymentCatalog) {
        let vertex = &self.snapshot.cost_map.vertex;
        let history = memberships(&self.router.costs().history, registry, catalog, vertex);
        self.providers = provider_catalog(&self.snapshot.catalog, &history);
    }
}

pub(super) fn refresh_name(catalog: &mut ModelCatalog, key: &str, incoming: Option<&str>) {
    let model = match incoming {
        Some("openrouter") => key.split_once('/').map_or(key, |(_, rest)| rest),
        Some(_) => key,
        None => return,
    };
    if model.starts_with("mistral/") {
        return;
    }
    release(catalog, model);
    let rule = openai_rule(model).filter(|_| incoming == Some("openai"));
    catalog.generalizations.routing.splice(..0_usize, rule);
    let current = catalog.entries.get(model);
    for &(_, provider, registered) in INFERENCE {
        if current.is_some_and(|row| row.fields.metadata.litellm_provider == provider) {
            break;
        }
        if registered && Some(provider) == incoming {
            hint(catalog, model, provider);
            break;
        }
    }
}

fn hint<'map>(map: &'map mut ModelCatalog, name: &str, provider: &str) -> &'map mut CatalogEntry {
    let slot = map.entries.entry(name.to_owned());
    let entry = slot.or_insert_with(|| CatalogEntry {
        name: name.to_owned(),
        fields: ModelFields::default(),
        prices: PriceFields::default(),
    });
    provider.clone_into(&mut entry.fields.metadata.litellm_provider);
    entry
}

fn free_key(catalog: &ModelCatalog, index: &mut usize) -> String {
    let mut key = format!("cohere_chat/{index}");
    while catalog.entries.contains_key(&key) {
        *index = index.saturating_add(1);
        key = format!("cohere_chat/{index}");
    }
    key
}

// Only a synthetic prefix target sits under a key other than its name. Move it before a real name writes there.
fn release(catalog: &mut ModelCatalog, key: &str) {
    if catalog.entries.get(key).is_none_or(|row| row.name == key) {
        return;
    }
    let free = free_key(catalog, &mut 0_usize);
    let moved = Arc::<str>::from(free.as_str());
    if let Some(row) = catalog.entries.remove(key) {
        catalog.entries.insert(free, row);
    }
    for target in catalog.lookup.values_mut() {
        if **target == *key {
            *target = Arc::clone(&moved);
        }
    }
}

// Prefix checks use metadata aliases. Keep their targets separate from mutable bare-name inference.
fn prefix_members(catalog: &mut ModelCatalog, source: &ModelCatalog, history: &Memberships) {
    let chat = history.get(&Set::CohereChat);
    catalog.lookup.clone_from(&source.lookup);
    let mut targets = BTreeMap::new();
    let mut index = 0_usize;
    let aliases = chat.into_iter().flatten();
    for name in source.lookup.keys().chain(aliases) {
        let row = source.metadata(name);
        let cohere = chat.is_some_and(|names| names.contains(name));
        if !cohere && catalog.metadata(name) == row {
            continue;
        }
        let canonical = row.map_or(name.as_str(), |model| model.model);
        let target = targets.entry((canonical, cohere)).or_insert_with(|| {
            let key = free_key(catalog, &mut index);
            if let Some(original) = source.entries.get(canonical) {
                catalog.entries.insert(key.clone(), original.clone());
            }
            if cohere {
                canonical.clone_into(&mut hint(catalog, &key, "cohere_chat").name);
            }
            Arc::<str>::from(key)
        });
        catalog.lookup.insert(name.clone(), Arc::clone(target));
    }
}

pub(super) fn expanded(source: &ModelCatalog) -> ModelCatalog {
    let mut catalog = ModelCatalog::default();
    catalog.entries.clone_from(&source.entries);
    // Known provider-set labels are at most 29 bytes. Never multiply an arbitrary label by its aliases.
    for name in source.lookup.keys() {
        if let Some(row) = source.metadata(name)
            && name != row.model
            && row.provider.len() <= 32
        {
            hint(&mut catalog, name, row.provider).fields.metadata.mode = row.mode;
        }
    }
    catalog
}

// Inference skips a catalog row for an ft: name, so a registered one routes to openai by its exact name.
fn openai_rule(name: &str) -> Option<RoutingRule> {
    let mut pattern = String::from("(?-i)^ft:");
    for character in name.strip_prefix("ft:")?.chars() {
        if "\\.+*?()|[]{}^$#".contains(character) {
            pattern.push('\\');
        }
        pattern.push(character);
    }
    let quoted = serde_json::to_string(&format!("{pattern}$")).ok()?;
    let rule = format!(r#"{{"pattern":{quoted},"model_info":{{"litellm_provider":"openai"}}}}"#);
    let compiled = CatalogGeneralizations::install(vec![RawValue::from_string(rule).ok()?]);
    compiled.0.routing.pop()
}

pub(super) fn provider_catalog(source: &ModelCatalog, history: &Memberships) -> ModelCatalog {
    let mut catalog = expanded(source);
    catalog.generalizations =
        CatalogGeneralizations::install(source.generalizations.rules.clone()).0;
    let chat = history.get(&Set::OpenAiChatCompletion).into_iter();
    let routing = chat.flatten().map(String::as_str).filter_map(openai_rule);
    catalog.generalizations.routing.splice(..0_usize, routing);
    for &(set, provider, _) in INFERENCE.iter().rev() {
        for name in history.get(&set).into_iter().flatten() {
            hint(&mut catalog, name, provider);
        }
    }
    let keys = history.get(&Set::MistralChat).into_iter().flatten();
    for key in keys.filter(|key| key.starts_with("mistral/")) {
        hint(&mut catalog, key, "mistral");
    }
    prefix_members(&mut catalog, source, history);
    catalog
}

// Hosted capabilities come from the new catalog. Only an OpenAI name it lacks or skips keeps its membership.
pub(super) fn hosted_catalog(
    source: &ModelCatalog,
    history: &Memberships,
    model: &str,
) -> Option<ModelCatalog> {
    let name = model
        .split_once("responses/")
        .map_or(model, |(_, rest)| rest);
    let sets = [Set::OpenAiChatCompletion, Set::OpenAiTextCompletion];
    let retained = sets
        .iter()
        .any(|set| history.get(set).is_some_and(|names| names.contains(name)));
    let current = source.entries.get(name);
    let skipped = name.starts_with("ft:");
    if !retained
        || current.is_some_and(|row| !skipped || row.fields.metadata.litellm_provider != "openai")
    {
        return None;
    }
    let mut catalog = ModelCatalog::default();
    catalog.entries.clone_from(&source.entries);
    catalog.lookup.clone_from(&source.lookup);
    catalog.generalizations =
        CatalogGeneralizations::install(source.generalizations.rules.clone()).0;
    // Either set adds user. Only the text set keeps a registered ft: name that the chat set skips in a catalog.
    hint(&mut catalog, name, "text-completion-openai");
    Some(catalog)
}

// BackendSource otherwise folds the declaration into both backend names before lookup.
pub(super) fn pricing_input<'params>(
    params: &'params JsonObject,
    declared: Option<&str>,
) -> (Cow<'params, JsonObject>, RouterMetadata) {
    let mut pricing = Cow::Borrowed(params);
    let mut metadata = RouterMetadata::CostMapOnly;
    if declared.is_some()
        && let Some(Json::Text(provider)) = pricing.to_mut().shift_remove("custom_llm_provider")
    {
        metadata = RouterMetadata::Declared(provider);
    }
    (pricing, metadata)
}
