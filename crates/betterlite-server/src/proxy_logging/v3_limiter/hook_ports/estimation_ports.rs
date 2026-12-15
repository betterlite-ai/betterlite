use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::genai_chat_input::TranslationContext;
use betterlite_core::schema::SchemaLimits;
use betterlite_core::shadow_requests::surfaces::environment::empty_cache;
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
    GenAiTranslation, GenAiTranslationRequest, InputTokenCounter, ResponsesInput,
    ResponsesInputRequest, TokenCounterRequest, TranslatedChat,
};
use betterlite_tokenizer::count::Counter;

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
}

impl GenAiTranslation for OwnedTranslation {
    fn translate_generate_content(
        &self,
        request: &GenAiTranslationRequest<'_>,
    ) -> Option<TranslatedChat> {
        let Some(router) = self.router.get() else {
            let owned_resolution = self.resolution.context();
            return translate(&owned_resolution, &self.capabilities, self.limits, request);
        };
        let router_resolution = router.lookup.resolution();
        translate(&router_resolution, &self.capabilities, self.limits, request)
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
    pub(super) cache: Option<DualLocalCache>,
    pub(super) limits: ApiLimits,
}

impl OwnedResponsesInput {
    #[must_use]
    pub(super) fn new() -> Self {
        Self {
            cache: empty_cache().ok(),
            limits: ApiLimits::default(),
        }
    }
}

impl ResponsesInput for OwnedResponsesInput {
    fn transform_responses_api_input(&self, request: &ResponsesInputRequest<'_>) -> Vec<Json> {
        let Some(cache) = self.cache.as_ref() else {
            return Vec::new();
        };
        let cached = CachedResponsesInput {
            cache,
            limits: self.limits,
        };
        cached.transform_responses_api_input(request)
    }
}

pub(super) struct OwnedInputTokenCounter {
    pub(super) counter: Arc<Counter>,
}

#[async_trait]
impl InputTokenCounter for OwnedInputTokenCounter {
    async fn count_tokens(&self, request: &TokenCounterRequest<'_>) -> Option<i64> {
        self.counter.count_tokens(request).await
    }
}
