use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Display;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::api::rerank_provider_plan::RerankSettings;
use betterlite_config::sections::{cohere_rerank_settings, jina_infinity_rerank};
use betterlite_core::api::rerank_call::{AsyncRerankArgs, AsyncRerankPlan, PlanEntry, arerank};
use betterlite_core::api::rerank_provider_plan::plan::{
    CatalogIdentity, RerankException, RerankPlan,
};
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_models::decisions::Json;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;
use betterlite_models::source::{CatalogSnapshot, CatalogStore};
use betterlite_openai::api::rerank_contracts::records::RerankResponse;
use betterlite_provider::api::rerank_operations::logging::logging_state;
use betterlite_vertex::token_cache::CredentialCache;
use secrecy::ExposeSecret as _;

use crate::server::chat_setup::vertex_embedding::vertex_credential_cache;
use crate::state::ServerState;

use super::RerankRouter;
use super::operations::{ProxyOperations, RerankContext};

// The no-router branch: litellm.arerank runs directly with the request's model string
pub(crate) struct DirectRerank {
    pub(crate) server: Arc<ServerState>,
    settings: RerankSettings,
    cohere: cohere_rerank_settings::Settings,
    host: jina_infinity_rerank::Settings,
    environment: BTreeMap<String, String>,
    // each rerank resolves its provider over the map this store holds when the call starts
    pub(super) model_cost: Arc<CatalogStore>,
    known_model_names: BTreeSet<String>,
    custom_providers: BTreeSet<String>,
    registry: JSONProviderRegistry,
    globals: GlobalCredentials,
    vertex_mint: CredentialCache,
}

impl DirectRerank {
    pub(crate) fn from_server(state: &Arc<ServerState>) -> Self {
        let config = &state.config;
        let provider = &config.sections.embedding_provider_settings;
        let environment = environment(state);
        Self {
            server: Arc::clone(state),
            settings: RerankSettings {
                api_key: provider
                    .api_key
                    .clone()
                    .filter(|key| !key.expose_secret().is_empty()),
                api_base: provider.api_base.clone().filter(|base| !base.is_empty()),
                headers: (!provider.headers.is_empty()).then(|| provider.headers.clone()),
                togetherai_api_key: None,
                drop_params: config.sections.drop_params.policy.global_drop_params,
            },
            cohere: config.sections.cohere_rerank_settings.clone(),
            host: config.sections.jina_infinity_rerank.clone(),
            environment,
            model_cost: Arc::clone(&state.shared.model_cost),
            known_model_names: config
                .model_list
                .iter()
                .map(|deployment| deployment.model_name.clone())
                .collect(),
            custom_providers: BTreeSet::new(),
            registry: JSONProviderRegistry::load(),
            globals: GlobalCredentials::from(config),
            vertex_mint: vertex_credential_cache(state),
        }
    }

    pub(super) fn resolution<'call>(
        &'call self,
        snapshot: &'call CatalogSnapshot,
    ) -> ResolutionContext<'call> {
        ResolutionContext {
            catalog: snapshot.catalog.as_ref(),
            known_model_names: &self.known_model_names,
            custom_providers: &self.custom_providers,
            environment: &self.environment,
            registry: self.registry.clone(),
            policies: ProviderPolicies::default(),
            globals: self.globals.clone(),
        }
    }
}

#[async_trait]
impl RerankRouter for DirectRerank {
    async fn arerank(&self, args: AsyncRerankArgs) -> Result<RerankResponse, RerankException> {
        let redactor = &self.server.executor.redactor;
        let model_cost = self.model_cost.load();
        let context = self.resolution(&model_cost);
        let identity = CatalogIdentity { context: &context };
        let call_id = args
            .kwargs
            .get("litellm_call_id")
            .and_then(json_text)
            .unwrap_or_default();
        let mut logging = logging_state(redactor, "arerank", &args.model, &call_id, &args.kwargs)
            .map_err(|error| logging_failure(&args.model, &error))?;
        let operations = ProxyOperations::new(RerankContext {
            environment: &self.environment,
            cohere: &self.cohere,
            host: &self.host,
            server: self.server.as_ref(),
            redactor,
            vertex_mint: &self.vertex_mint,
        });
        let plan = RerankPlan {
            identity: &identity,
            operations: &operations,
            settings: &self.settings,
            secrets: &self.server.shared.live_secrets,
            redactor,
        };
        let entry = PlanEntry { plan: &plan };
        let async_plan = AsyncRerankPlan {
            identity: &identity,
            entry: &entry,
            redactor,
        };
        arerank(&async_plan, args, &mut logging).await
    }
}

// LiteLLM applies the YAML environment_variables to the process before serving, so the rerank provider reads them too
pub(crate) fn environment(state: &ServerState) -> BTreeMap<String, String> {
    let mut environment = state.shared.environment.clone();
    for (name, value) in &state.config.environment_variables {
        match value {
            Some(secret) => {
                environment.insert(name.clone(), secret.expose_secret().to_owned());
            }
            None => {
                environment.remove(name);
            }
        }
    }
    environment
}

pub(super) fn json_text(value: &Json) -> Option<String> {
    match value {
        Json::Text(text) => Some(text.clone()),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => None,
    }
}

fn logging_failure<T>(model: &str, error: &T) -> RerankException
where
    T: Display + ?Sized,
{
    let message = error.to_string();
    RerankException {
        class: ErrorClass::Unclassified(Box::new(ErrorContext {
            message: message.clone(),
            model: Some(model.to_owned()),
            provider: None,
            max_retries: None,
            num_retries: None,
            body_type: None,
            body_param: None,
            body_code: None,
        })),
        message,
    }
}
