use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::api::rerank_provider_plan::{Environment, RerankSettings};
use betterlite_config::sections::{cohere_rerank_settings, jina_infinity_rerank};
use betterlite_core::api::rerank_call::{AsyncRerankArgs, AsyncRerankPlan, PlanEntry, arerank};
use betterlite_core::api::rerank_provider_plan::plan::{
    CatalogIdentity, RerankException, RerankPlan,
};
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::types::{
    CallbackPolicy, DynamicCallbacks, RequestLoggingFlags,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::decisions::Json;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;
use betterlite_openai::api::rerank_contracts::records::RerankResponse;
use chrono::Utc;
use indexmap::IndexMap;
use secrecy::ExposeSecret as _;
use uuid::Uuid;

use crate::state::ServerState;

use super::RerankRouter;
use super::operations::ProxyOperations;

// The no-router branch: litellm.arerank runs directly with the request's model string
pub(crate) struct DirectRerank {
    server: Arc<ServerState>,
    settings: RerankSettings,
    cohere: cohere_rerank_settings::Settings,
    host: jina_infinity_rerank::Settings,
    environment: BTreeMap<String, String>,
    catalog: Arc<ModelCatalog>,
    known_model_names: BTreeSet<String>,
    custom_providers: BTreeSet<String>,
    registry: JSONProviderRegistry,
    globals: GlobalCredentials,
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
                environment: Environment::default().resolve(&environment),
            },
            cohere: config.sections.cohere_rerank_settings.clone(),
            host: config.sections.jina_infinity_rerank.clone(),
            environment,
            catalog: Arc::clone(&state.shared.bundled_catalog),
            known_model_names: config
                .model_list
                .iter()
                .map(|deployment| deployment.model_name.clone())
                .collect(),
            custom_providers: BTreeSet::new(),
            registry: JSONProviderRegistry::load(),
            globals: GlobalCredentials::from(config),
        }
    }

    // LiteLLM builds its logging object before the provider runs, so update_from_kwargs sees the call's kwargs
    fn logging(
        &self,
        model: &str,
        call_id: &str,
        kwargs: &IndexMap<String, Json>,
    ) -> Result<LoggingState, RerankException> {
        let init = LoggingInit {
            model: model.to_owned(),
            call_type: String::from("arerank"),
            start_time: Utc::now().fixed_offset(),
            litellm_call_id: call_id.to_owned(),
            function_id: String::new(),
            messages: None,
            stream: None,
            litellm_trace_id: None,
            kwargs: kwargs.clone(),
            litellm_params: IndexMap::new(),
            callback_dynamic_params: IndexMap::new(),
            trusted_callback_vars: Vec::new(),
            standard_built_in_tools_params: IndexMap::new(),
            dynamic_callbacks: DynamicCallbacks::default(),
            applied_guardrails: None,
            request_logging: RequestLoggingFlags::default(),
            callback_policy: CallbackPolicy::default(),
        };
        let mut context = CorrelationContext::default();
        LoggingState::new(
            init,
            CorrelationSetup {
                context: &mut context,
                settings: CorrelationSettings::default(),
            },
            &self.server.executor.redactor,
            || Uuid::new_v4().to_string(),
            Duration::default,
        )
        .map_err(|error| logging_failure(model, &error))
    }
}

#[async_trait]
impl RerankRouter for DirectRerank {
    async fn arerank(&self, args: AsyncRerankArgs) -> Result<RerankResponse, RerankException> {
        let redactor = &self.server.executor.redactor;
        let context = ResolutionContext {
            catalog: self.catalog.as_ref(),
            known_model_names: &self.known_model_names,
            custom_providers: &self.custom_providers,
            environment: &self.environment,
            registry: self.registry.clone(),
            policies: ProviderPolicies::default(),
            globals: self.globals.clone(),
        };
        let identity = CatalogIdentity { context: &context };
        let call_id = args
            .kwargs
            .get("litellm_call_id")
            .and_then(json_text)
            .unwrap_or_default();
        let mut logging = self.logging(&args.model, &call_id, &args.kwargs)?;
        let operations = ProxyOperations::new(
            &self.environment,
            &self.cohere,
            &self.host,
            self.server.shared.client.clone(),
            redactor,
        );
        let plan = RerankPlan {
            identity: &identity,
            operations: &operations,
            settings: &self.settings,
            environment: &self.environment,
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
fn environment(state: &ServerState) -> BTreeMap<String, String> {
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

fn json_text(value: &Json) -> Option<String> {
    match value {
        Json::Text(text) => Some(text.clone()),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => None,
    }
}

fn logging_failure<T>(model: &str, error: &T) -> RerankException
where
    T: std::fmt::Display + ?Sized,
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
