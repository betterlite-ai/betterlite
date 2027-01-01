mod served;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Display;
use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use betterlite_config::api::rerank_provider_plan::RerankSettings;
use betterlite_config::sections::{cohere_rerank_settings, jina_infinity_rerank};
use betterlite_core::api::rerank_call::{AsyncRerankArgs, AsyncRerankPlan, PlanEntry, arerank};
use betterlite_core::api::rerank_provider_plan::plan::{
    CatalogIdentity, RerankException, RerankPlan,
};
use betterlite_error::error::message::set_class_message;
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;
use betterlite_models::source::{CatalogSnapshot, CatalogStore};
use betterlite_openai::api::rerank_contracts::records::RerankResponse;
use betterlite_sdk::call_wrapper::error::{CallError, plain_error};
use betterlite_sdk::call_wrapper::ports::WrapperClock;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_server_ops::policy_catalog_routes::sdk::ports::Runtime;
use betterlite_vertex::token_cache::CredentialCache;
use secrecy::ExposeSecret as _;
use tokio::sync::OnceCell;

use crate::app::inference::attempt_logging::own_call::OwnCallLoggingSlot;
use crate::app::inference::attempt_metadata::AttemptMetadata;
use crate::app::inference::route_ports::router_rerank::router_request;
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
    own: OwnCallLoggingSlot,
    // update_response_metadata over the server's cost service, built on the first call
    metadata: OnceCell<AttemptMetadata>,
    clock: Arc<dyn WrapperClock>,
}

pub(crate) const HIDDEN_PARAMS: &str = "_hidden_params";
const ARERANK: &str = "arerank";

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
            own: OwnCallLoggingSlot::default(),
            metadata: OnceCell::new(),
            clock: Arc::new(Runtime {
                start: Instant::now(),
            }),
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
        self.attempt(args, None).await
    }
}

impl DirectRerank {
    // litellm.arerank's @client builds the call's OwnCallLogging state, which the provider code writes and the exits log; a router's handed object times the answer
    pub(crate) async fn attempt(
        &self,
        args: AsyncRerankArgs,
        handed: Option<&LoggingHandle>,
    ) -> Result<RerankResponse, RerankException> {
        // the kwargs @client sees: query, documents and the other named arguments beside the rest
        let (model, mut request) = router_request(args.clone());
        request.insert("model".to_owned(), Json::Text(model.clone()));
        let mut call = self.opened(&model, &request).await?;
        let mut response = match self.provider_rerank(args, &mut call.state).await {
            Ok(response) => response,
            Err(exception) => {
                let mut class = exception.class.clone();
                set_class_message(&mut class, exception.message.clone());
                call.own
                    .failed(call.state, &class, None, self.clock.now())
                    .await;
                return Err(exception);
            }
        };
        self.served(call, &mut response, handed).await?;
        Ok(response)
    }

    async fn provider_rerank(
        &self,
        args: AsyncRerankArgs,
        logging: &mut LoggingState,
    ) -> Result<RerankResponse, RerankException> {
        let redactor = &self.server.executor.redactor;
        let model_cost = self.model_cost.load();
        let context = self.resolution(&model_cost);
        let identity = CatalogIdentity { context: &context };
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
        arerank(&async_plan, args, logging).await
    }
}

// the record as the provider code built it, its hidden params where update_answer lifts them out
pub(crate) fn answer_body(response: &RerankResponse) -> Result<Json, CallError> {
    let mut fields: JsonObject = serde_json::to_value(response)
        .and_then(serde_json::from_value)
        .map_err(|error| CallError::from(plain_error(&error.to_string())))?;
    let hidden: JsonObject = response.hidden_params.clone().into_iter().collect();
    fields.insert(String::from(HIDDEN_PARAMS), Json::Object(hidden));
    Ok(Json::Object(fields))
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
