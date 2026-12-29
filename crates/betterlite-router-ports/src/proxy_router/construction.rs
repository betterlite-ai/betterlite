use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::sync::Arc;

use betterlite_context::anthropic_catalog_lookup::RawCatalog;
use betterlite_context::bedrock_model::get_bedrock_base_model;
use betterlite_models::catalog::{CatalogEntry, ModelCatalog};
use betterlite_models::decisions::Json;
use betterlite_models::entry::ModelFields;
use betterlite_models::model_metadata_resolution::names::{ModelCostMap, VertexModelSets};
use betterlite_models::model_registration::{
    CostMapFetcher, JsonObject, ModelCostEntries, ModelRegistry, RegistrationEnvironment,
};
use betterlite_models::price_fields::PriceFields;
use betterlite_models::provider_model_sets::ProviderModelSet as Set;
use betterlite_models::resolution::{ResolutionContext, ResolutionRequest, resolve};
use betterlite_models::source::CatalogSnapshot;
use betterlite_router::access_windows::window::access_windows_config_error;
use betterlite_router::catalog_updates::admission::admit_provider;
use betterlite_router::catalog_updates::catalog::{CatalogHandle, DeploymentCatalog};
use betterlite_router::catalog_updates::updater::{CatalogEffects, CatalogUpdater};
use betterlite_router::deployment_clients::mismatch::credential_mismatch_warning;
use betterlite_router::deployment_identity::construct::{Construction, ConstructionPolicy};
use betterlite_router::deployment_identity::error::InvalidDeployment;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::deployment_pricing::PricingInputs;
use betterlite_router::static_eligibility::environment::active_in_environment;
use betterlite_router::strategy_router_kind::classify_strategy_router_model;
use futures_util::FutureExt as _;
use jiff::tz::TimeZoneDatabase;
use uuid::Uuid;

use super::error::ProxyRouterError;
use super::follow::validate_history;
use super::model_info::RouterModelInfo;
use super::parts::RouterParts;

// Registration must settle without downloading while the registry is locked.
#[derive(Debug, thiserror::Error)]
#[error("deployment construction never downloads a cost map")]
pub struct NoFetchError;

pub(super) struct NoFetch;

pub(super) static NO_FETCH: NoFetch = NoFetch;

impl CostMapFetcher for NoFetch {
    type Error = NoFetchError;

    fn get_model_cost_map(
        &self,
        _url: &str,
        _max_attempts: u32,
    ) -> impl Future<Output = Result<ModelCostEntries, NoFetchError>> + Send {
        ready(Err(NoFetchError))
    }
}

// The checks _create_deployment runs on a deployment that B401 owns: access windows, the credential warning and the environment gate.
pub(super) struct ConfigPolicy<'call, 'resolution> {
    pub(super) environment: Option<&'call str>,
    pub(super) timezones: TimeZoneDatabase,
    pub(super) resolution: &'call ResolutionContext<'resolution>,
}

impl ConstructionPolicy for ConfigPolicy<'_, '_> {
    fn check_access_windows(
        &self,
        model_info: &JsonObject,
        model_name: &str,
    ) -> Result<(), InvalidDeployment> {
        access_windows_config_error(model_info, model_name, &self.timezones)
            .map_or(Ok(()), |message| {
                Err(InvalidDeployment::Rejected { message })
            })
    }

    fn warn_credential_mismatch(&self, model_name: &str, litellm_params: &JsonObject) {
        let Some(Json::Text(model)) = litellm_params.get("model") else {
            return;
        };
        let custom_llm_provider = match litellm_params.get("custom_llm_provider") {
            Some(Json::Text(provider)) => Some(provider.as_str()),
            _ => None,
        };
        let resolved = resolve(
            &ResolutionRequest {
                model: model.as_str(),
                custom_llm_provider,
                api_base: None,
                api_key: None,
            },
            self.resolution,
        )
        .ok();
        let provider = resolved.as_ref().map(|known| known.provider.slug());
        if let Some(warning) = credential_mismatch_warning(model_name, litellm_params, provider) {
            tracing::warn!("{warning}");
        }
    }

    fn is_active_for_environment(
        &self,
        model_info: &JsonObject,
    ) -> Result<bool, InvalidDeployment> {
        active_in_environment(model_info, self.environment).map_err(|error| {
            InvalidDeployment::Rejected {
                message: error.to_string(),
            }
        })
    }
}

// The parts of _add_deployment other tasks own: this router keeps no budgets and no strategy routers, and it is built once.
pub(super) struct RouterEffects<'call, 'resolution> {
    pub(super) resolution: &'call ResolutionContext<'resolution>,
}

impl CatalogEffects for RouterEffects<'_, '_> {
    fn admit(&self, spec: &DeploymentSpec) -> Result<(), InvalidDeployment> {
        admit_provider(spec, self.resolution)
    }

    fn registered(&self, _spec: &DeploymentSpec) {}

    fn released(&self, _spec: &DeploymentSpec) {}

    // the answer only picks whether finalize_adaptive runs, and this router's finalize_adaptive does nothing
    #[cfg_attr(test, mutants::skip)]
    fn participates_in_adaptive(&self, _spec: &DeploymentSpec) -> bool {
        false
    }

    fn finalize_adaptive(&self, _catalog: &DeploymentCatalog) {}

    fn invalidated(&self) {}
}

// Router.set_model_list over the production ports: the catalog the update publishes and the cost map the registry leaves.
pub(super) fn build_catalog(
    parts: &RouterParts,
    model_info: &RouterModelInfo<'_, '_>,
    registry: &mut ModelRegistry,
) -> Result<Arc<DeploymentCatalog>, ProxyRouterError> {
    let handle = CatalogHandle::default();
    let policy = ConfigPolicy {
        environment: parts.construction.environment.as_deref(),
        timezones: parts.timezones.clone(),
        resolution: model_info.resolution,
    };
    let effects = RouterEffects {
        resolution: model_info.resolution,
    };
    let environment = RegistrationEnvironment {
        lookup: model_info,
        fetcher: &NO_FETCH,
        generalizations: &model_info.resolution.catalog.generalizations,
        bedrock_base_model: get_bedrock_base_model,
    };
    let pricing = PricingInputs {
        ptu_cost_attribution: parts.construction.ptu_cost_attribution,
        is_strategy_router: |model| classify_strategy_router_model(model).is_some(),
    };
    let variables: BTreeMap<String, String> = BTreeMap::new();
    let mut updater = CatalogUpdater {
        catalog: &handle,
        effects: &effects,
        env_vars: &variables,
        construction: Construction {
            registry,
            environment: &environment,
            pricing: &pricing,
            policy: &policy,
            new_id: || Uuid::new_v4().to_string(),
            ignore_invalid_deployments: true,
        },
    };
    // every port answers a ready future, so one poll settles the whole update
    let update = updater.set_model_list(&parts.entries, &parts.generated_ids);
    let Some(outcome) = update.now_or_never() else {
        return Err(ProxyRouterError::ConstructionPending);
    };
    outcome?;
    Ok(handle.load_full())
}

// get_llm_provider checks individual sets in this order. The listing groups overlap.
pub(super) const INFERENCE: &[(Set, &str)] = &[
    (Set::OpenAiChatCompletion, "openai"),
    (Set::OpenAiTextCompletion, "text-completion-openai"),
    (Set::Anthropic, "anthropic"),
    (Set::Cohere, "cohere"),
    (Set::CohereChat, "cohere_chat"),
    (Set::MistralChat, "mistral"),
    (Set::Openrouter, "openrouter"),
    (Set::VertexChat, "vertex_ai-chat-models"),
    (Set::VertexCodeChat, "vertex_ai-code-chat-models"),
    (Set::VertexText, "vertex_ai-text-models"),
    (Set::VertexCodeText, "vertex_ai-code-text-models"),
    (Set::VertexLanguage, "vertex_ai-language-models"),
    (Set::VertexEmbedding, "vertex_ai-embedding-models"),
    (Set::VertexVision, "vertex_ai-vision-models"),
    (Set::VertexAiImage, "vertex_ai-image-models"),
    (Set::VertexAiVideo, "vertex_ai-video-models"),
    (Set::Ai21Chat, "ai21"),
    (Set::Ai21, "ai21"),
    (Set::AlephAlpha, "aleph_alpha"),
    (Set::NlpCloud, "nlp_cloud"),
    (Set::Bedrock, "bedrock"),
    (Set::BedrockConverse, "bedrock_converse"),
    (Set::Watsonx, "watsonx"),
    (Set::Empower, "empower"),
    (Set::GradientAi, "gradient_ai"),
];

// Prefix normalization reads metadata through the alias index. Bare inference reads entries directly.
pub(super) fn add_provider_hints<F>(catalog: &mut ModelCatalog, model: &str, provider: F)
where
    F: Fn(&str) -> Option<&'static str>,
{
    let mut add = |name: &str| {
        let Some(slug) = provider(name) else {
            return;
        };
        let entry = catalog
            .entries
            .entry(name.to_owned())
            .or_insert_with(|| CatalogEntry {
                name: name.to_owned(),
                fields: ModelFields::default(),
                prices: PriceFields::default(),
            });
        slug.clone_into(&mut entry.fields.metadata.litellm_provider);
        catalog.lookup.insert(name.to_owned(), Arc::from(name));
    };
    if let Some(bare) = model.strip_prefix("cohere/") {
        add(bare);
    } else if let Some(azure) = model.strip_prefix("azure/") {
        add(azure);
        add(&format!("mistral/{azure}"));
    } else {
        add(model);
    }
}

pub struct RouterCosts {
    pub providers: BTreeMap<String, &'static str>,
    pub snapshot: Arc<CatalogSnapshot>,
    pub map: Arc<ModelCostMap>,
    pub fast_mode: Arc<RawCatalog>,
}

// Only inbound maps have a byte limit. Runtime registrations can extend an already validated map.
pub(super) fn registered_cost_map(
    registry: &ModelRegistry,
    snapshot: Arc<CatalogSnapshot>,
) -> Result<Arc<RouterCosts>, ProxyRouterError> {
    validate_history(&registry.provider_sets)?;
    let bytes = serde_json::to_vec(&registry.model_cost)?;
    let entries = serde_json::from_slice(&bytes)?;
    let vertex = VertexModelSets::build(&entries);
    let cost_map = ModelCostMap { entries, vertex };
    let fast_mode: RawCatalog = serde_json::from_slice(&bytes)?;
    let mut providers = BTreeMap::new();
    for &(set, provider) in INFERENCE.iter().rev() {
        for name in registry.provider_sets.sets.get(&set).into_iter().flatten() {
            providers.insert(name.clone(), provider);
        }
    }
    // The current catalog already resolves matching rows without a historical hint.
    providers.retain(|name, provider| {
        snapshot
            .catalog
            .entries
            .get(name)
            .is_none_or(|entry| entry.fields.metadata.litellm_provider != *provider)
    });
    Ok(Arc::new(RouterCosts {
        providers,
        snapshot,
        map: Arc::new(cost_map),
        fast_mode: Arc::new(fast_mode),
    }))
}
