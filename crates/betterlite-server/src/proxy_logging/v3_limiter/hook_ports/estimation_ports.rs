use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::genai_chat_input::TranslationContext;
use betterlite_core::api::responses_tool_results::caller_store::ToolCallStore;
use betterlite_core::schema::SchemaLimits;
use betterlite_models::catalog::{BundledCatalog, ModelCatalog};
use betterlite_models::decisions::Json;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;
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
    resolution: OwnedResolution,
    capabilities: CatalogCapabilities,
    limits: SchemaLimits,
}

struct OwnedResolution {
    catalog: Arc<ModelCatalog>,
    known_model_names: BTreeSet<String>,
    custom_providers: BTreeSet<String>,
    environment: BTreeMap<String, String>,
    registry: JSONProviderRegistry,
    policies: ProviderPolicies,
    globals: GlobalCredentials,
}

impl OwnedResolution {
    fn new() -> Self {
        let mut bundled = BundledCatalog::default();
        let catalog = bundled.get();
        Self {
            catalog,
            known_model_names: BTreeSet::new(),
            custom_providers: BTreeSet::new(),
            environment: BTreeMap::new(),
            registry: JSONProviderRegistry::default(),
            policies: ProviderPolicies::default(),
            globals: GlobalCredentials::default(),
        }
    }

    fn context(&self) -> ResolutionContext<'_> {
        ResolutionContext {
            catalog: self.catalog.as_ref(),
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
    pub(super) fn new(router: Arc<RouterHandle>) -> Self {
        let resolution = OwnedResolution::new();
        let completion = CompletionCatalog::new(resolution.catalog.as_ref());
        let capabilities = CatalogCapabilities {
            chat_models: completion.chat_models,
            text_models: completion.text_models,
        };
        Self {
            router,
            resolution,
            capabilities,
            limits: SchemaLimits::default(),
        }
    }

    #[must_use]
    pub(super) fn select_resolution<Answer, Visit>(&self, visit: Visit) -> Answer
    where
        Visit: FnOnce(&ResolutionContext<'_>) -> Answer,
    {
        let Some(router) = self.router.get() else {
            let owned_resolution = self.resolution.context();
            return visit(&owned_resolution);
        };
        let router_resolution = router.lookup.resolution();
        visit(&router_resolution)
    }
}

impl GenAiTranslation for OwnedTranslation {
    fn translate_generate_content(
        &self,
        request: &GenAiTranslationRequest<'_>,
    ) -> Option<TranslatedChat> {
        self.select_resolution(|resolution| {
            translate(resolution, &self.capabilities, self.limits, request)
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
