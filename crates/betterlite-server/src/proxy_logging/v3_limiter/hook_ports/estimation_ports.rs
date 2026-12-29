use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::genai_chat_input::TranslationContext;
use betterlite_core::api::responses_tool_results::caller_store::ToolCallStore;
use betterlite_core::schema::SchemaLimits;
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::decisions::Json;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;
use betterlite_models::source::derived::CatalogDerived;
use betterlite_models::source::{CatalogSnapshot, CatalogStore};
use betterlite_openai::openai_base_config::CatalogCapabilities;
use betterlite_openai::text_completion_execution::catalog::CompletionCatalog;
use betterlite_rate_limit::token_estimation::services::responses::CachedResponsesInput;
use betterlite_rate_limit::token_estimation::services::{
    GenAiTranslation, GenAiTranslationRequest, ResponsesInput, ResponsesInputRequest,
    TranslatedChat,
};

use crate::proxy_logging::session_hooks::fields::caller_tool_calls;
use crate::proxy_router::handle::RouterHandle;

pub(crate) struct OwnedTranslation {
    router: Arc<RouterHandle>,
    resolution: OwnedResolution,
    model_cost: Arc<CatalogStore>,
    capabilities: CatalogDerived<CatalogCapabilities>,
    limits: SchemaLimits,
}

struct OwnedResolution {
    known_model_names: BTreeSet<String>,
    custom_providers: BTreeSet<String>,
    environment: BTreeMap<String, String>,
    registry: JSONProviderRegistry,
    policies: ProviderPolicies,
    globals: GlobalCredentials,
}

impl OwnedResolution {
    fn context<'call>(&'call self, catalog: &'call ModelCatalog) -> ResolutionContext<'call> {
        ResolutionContext {
            catalog,
            known_model_names: &self.known_model_names,
            custom_providers: &self.custom_providers,
            environment: &self.environment,
            registry: self.registry.clone(),
            policies: self.policies.clone(),
            globals: self.globals.clone(),
        }
    }
}

impl OwnedTranslation {
    #[must_use]
    pub(crate) fn new(
        router: Arc<RouterHandle>,
        model_cost: Arc<CatalogStore>,
        initial: &Arc<ModelCatalog>,
    ) -> Self {
        let resolution = OwnedResolution {
            known_model_names: BTreeSet::new(),
            custom_providers: BTreeSet::new(),
            environment: BTreeMap::new(),
            registry: JSONProviderRegistry::default(),
            policies: ProviderPolicies::default(),
            globals: GlobalCredentials::default(),
        };
        let capabilities = CatalogDerived::default();
        let current = model_cost.load();
        // Keep the names known at installation even if the store changed while building the ports.
        let seed = if Arc::ptr_eq(initial, &current.catalog) {
            current
        } else {
            Arc::new(CatalogSnapshot::from(Arc::clone(initial)))
        };
        let _initial = capabilities.get(&seed, grown_capabilities);
        Self {
            router,
            resolution,
            model_cost,
            capabilities,
            limits: SchemaLimits::default(),
        }
    }

    #[must_use]
    pub(crate) fn select_resolution<Answer, Visit>(&self, visit: Visit) -> Answer
    where
        Visit: FnOnce(&ResolutionContext<'_>, &CatalogCapabilities) -> Answer,
    {
        let snapshot = self.model_cost.load();
        let capabilities = self.capabilities.get(&snapshot, grown_capabilities);
        let Some(router) = self.router.get() else {
            let owned_resolution = self.resolution.context(&snapshot.catalog);
            return visit(&owned_resolution, &capabilities);
        };
        let router_resolution = router.lookup.resolution(&snapshot);
        visit(&router_resolution, &capabilities)
    }
}

fn grown_capabilities(
    snapshot: &CatalogSnapshot,
    previous: Option<&CatalogCapabilities>,
) -> CatalogCapabilities {
    let mut completion = CompletionCatalog::new(&snapshot.catalog);
    if let Some(known) = previous {
        completion
            .chat_models
            .extend(known.chat_models.iter().cloned());
        completion
            .text_models
            .extend(known.text_models.iter().cloned());
    }
    CatalogCapabilities {
        chat_models: completion.chat_models,
        text_models: completion.text_models,
    }
}

impl GenAiTranslation for OwnedTranslation {
    fn translate_generate_content(
        &self,
        request: &GenAiTranslationRequest<'_>,
    ) -> Option<TranslatedChat> {
        self.select_resolution(|resolution, capabilities| {
            translate(resolution, capabilities, self.limits, request)
        })
    }
}

fn translate<'context>(
    resolution: &'context ResolutionContext<'context>,
    capabilities: &'context CatalogCapabilities,
    limits: SchemaLimits,
    request: &GenAiTranslationRequest<'_>,
) -> Option<TranslatedChat> {
    let context = TranslationContext {
        resolution,
        model_capabilities: capabilities,
        limits,
    };
    context.translate_generate_content(request)
}

pub(super) struct OwnedResponsesInput {
    pub(super) cache: Arc<ToolCallStore>,
    pub(super) master_key: bool,
    pub(super) limits: ApiLimits,
}

impl ResponsesInput for OwnedResponsesInput {
    fn transform_responses_api_input(&self, request: &ResponsesInputRequest<'_>) -> Vec<Json> {
        let tool_calls = caller_tool_calls(&self.cache, self.master_key, Some(request.auth));
        let cached = CachedResponsesInput {
            cache: tool_calls.as_ref(),
            limits: self.limits,
        };
        cached.transform_responses_api_input(request)
    }
}
