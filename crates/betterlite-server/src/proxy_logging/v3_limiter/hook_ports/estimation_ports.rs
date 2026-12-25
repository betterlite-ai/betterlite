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
use betterlite_models::source::CatalogStore;
use betterlite_models::source::derived::CatalogDerived;
use betterlite_openai::openai_base_config::CatalogCapabilities;
use betterlite_openai::text_completion_execution::catalog::CompletionCatalog;
use betterlite_rate_limit::token_estimation::services::responses::CachedResponsesInput;
use betterlite_rate_limit::token_estimation::services::{
    GenAiTranslation, GenAiTranslationRequest, ResponsesInput, ResponsesInputRequest,
    TranslatedChat,
};

use crate::proxy_logging::session_hooks::fields::caller_tool_calls;
use crate::proxy_router::handle::RouterHandle;

pub(super) struct OwnedTranslation {
    router: Arc<RouterHandle>,
    // the server's live cost map, read per call while no router is installed
    model_cost: Arc<CatalogStore>,
    resolution: OwnedResolution,
    // the chat and text completion model sets of the loaded map, rebuilt once a swap replaced it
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
    fn new() -> Self {
        Self {
            known_model_names: BTreeSet::new(),
            custom_providers: BTreeSet::new(),
            environment: BTreeMap::new(),
            registry: JSONProviderRegistry::default(),
            policies: ProviderPolicies::default(),
            globals: GlobalCredentials::default(),
        }
    }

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
    pub(super) fn new(router: Arc<RouterHandle>, model_cost: Arc<CatalogStore>) -> Self {
        Self {
            router,
            model_cost,
            resolution: OwnedResolution::new(),
            capabilities: CatalogDerived::default(),
            limits: SchemaLimits::default(),
        }
    }

    #[must_use]
    pub(super) fn select_resolution<Answer, Visit>(&self, visit: Visit) -> Answer
    where
        Visit: FnOnce(&ResolutionContext<'_>) -> Answer,
    {
        let Some(router) = self.router.get() else {
            let loaded = self.model_cost.load();
            let owned_resolution = self.resolution.context(&loaded.catalog);
            return visit(&owned_resolution);
        };
        let router_loaded = router.lookup.model_cost.load();
        let router_resolution = router.lookup.resolution(&router_loaded);
        visit(&router_resolution)
    }

    // CompletionCatalog's model sets of the map loaded now, built once per reload
    #[must_use]
    pub(super) fn capabilities(&self) -> Arc<CatalogCapabilities> {
        let loaded = self.model_cost.load();
        self.capabilities.get(&loaded, |snapshot, _previous| {
            let completion = CompletionCatalog::new(&snapshot.catalog);
            CatalogCapabilities {
                chat_models: completion.chat_models,
                text_models: completion.text_models,
            }
        })
    }
}

impl GenAiTranslation for OwnedTranslation {
    fn translate_generate_content(
        &self,
        request: &GenAiTranslationRequest<'_>,
    ) -> Option<TranslatedChat> {
        let capabilities = self.capabilities();
        self.select_resolution(|resolution| {
            translate(resolution, &capabilities, self.limits, request)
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
