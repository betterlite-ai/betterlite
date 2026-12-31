pub mod executors;
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::resource_sdk_settings::Settings as SdkSettings;
use betterlite_config::tls::{TlsPolicy, TlsPolicyError};
use betterlite_core::api::decisions_send::format::DecisionsOutput;
use betterlite_core::decisions::{
    DecisionsArgs, DecisionsDeps, DecisionsEntryError, DecisionsPrepare, adecisions,
};
use betterlite_core::systemone::{
    DecisionsResponse, SystemOneArgs, SystemOneEntryError, asystemone,
};
use betterlite_foundry::responses::decisions::AzureAiDecisionsConfig;
use betterlite_http::interactions::base::clients::HttpClients;
use betterlite_logging::logging_pre_post::env::TracingSink;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::source::CatalogStore;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_openai::credentials::LiteLlmGlobals;
use betterlite_openai::decisions::call::azure::AzureAiConfig;
use betterlite_openai::decisions::transformation::provider_config::DecisionsProviderConfig as _;
use betterlite_vertex::genai::session::logging_env;
use futures_util::future::BoxFuture;

use crate::server::chat_setup::resolution_context;
use crate::state::ServerState;

// litellm.adecisions and litellm.asystemone on the server: what every call's DecisionsDeps borrow, built once
pub struct ServerDecisions {
    // the one live cost map, loaded once per call so a swap reaches the next decision
    model_cost: Arc<CatalogStore>,
    known_model_names: BTreeSet<String>,
    custom_providers: BTreeSet<String>,
    environment: BTreeMap<String, String>,
    credentials: GlobalCredentials,
    sdk: SdkSettings,
    global_drop_params: bool,
    tls: TlsPolicy,
    proxy: Arc<ProxyPolicy>,
    // the server's redactor lives on the chat executor
    executor: Arc<ChatExecutor>,
}

pub fn server_decisions(state: &ServerState) -> Result<ServerDecisions, TlsPolicyError> {
    let shared = &state.shared;
    let sections = &state.config.sections;
    Ok(ServerDecisions {
        model_cost: Arc::clone(&shared.model_cost),
        // chat_executor resolves the deployments with no configured names or custom providers either
        known_model_names: BTreeSet::new(),
        custom_providers: BTreeSet::new(),
        environment: shared.environment.clone(),
        credentials: GlobalCredentials::from(&state.config),
        sdk: sections.resource_sdk_settings.clone(),
        global_drop_params: sections.drop_params.policy.global_drop_params,
        tls: TlsPolicy::resolve(&state.config, &shared.environment, None)?,
        proxy: Arc::clone(&shared.client.policy),
        executor: Arc::clone(&state.executor),
    })
}

// adecisions and asystemone take the same deps, so the client's one call path reaches either by its arguments' type
pub trait DecisionEntry: Send {
    type Answer: Send;

    fn send(
        self,
        deps: DecisionsDeps<'_, HttpClients>,
    ) -> BoxFuture<'_, Result<Self::Answer, DecisionsEntryError>>;
}

impl DecisionEntry for DecisionsArgs {
    type Answer = DecisionsOutput;

    fn send(
        self,
        deps: DecisionsDeps<'_, HttpClients>,
    ) -> BoxFuture<'_, Result<DecisionsOutput, DecisionsEntryError>> {
        Box::pin(adecisions(deps, self))
    }
}

impl DecisionEntry for SystemOneArgs {
    type Answer = DecisionsResponse;

    fn send(
        self,
        deps: DecisionsDeps<'_, HttpClients>,
    ) -> BoxFuture<'_, Result<DecisionsResponse, SystemOneEntryError>> {
        Box::pin(asystemone(deps, self))
    }
}

impl ServerDecisions {
    // litellm.adecisions for DecisionsArgs and litellm.asystemone for SystemOneArgs, without a router: the decisions routes' no-router branch and the decision model's SDK call
    pub async fn send<Entry>(
        &self,
        args: Entry,
        logging: Option<&Mutex<LoggingState>>,
    ) -> Result<Entry::Answer, DecisionsEntryError>
    where
        Entry: DecisionEntry,
    {
        let snapshot = self.model_cost.load();
        let mut resolution = resolution_context(
            self.credentials.clone(),
            &snapshot.catalog,
            &self.environment,
            &self.known_model_names,
            &self.custom_providers,
        );
        resolution.policies = ProviderPolicies::from(self.model_cost.model_sets(&snapshot));
        let env = logging_env(&self.executor.redactor, &TracingSink);
        let mut clients = HttpClients::new(self.tls.clone(), Arc::clone(&self.proxy));
        let prepare = DecisionsPrepare {
            resolution: &resolution,
            // LiteLLM's module globals, the way get_llm_provider and the provider configs read them
            globals: LiteLlmGlobals {
                api_base: self.sdk.api_base.clone(),
                api_key: self.sdk.api_key.clone(),
                openai_key: self.sdk.openai_key.clone(),
                organization: self.sdk.organization.clone(),
            },
            // betterlite-foundry owns the Azure AI route, which betterlite-openai's call can only take as a closure
            azure_ai: AzureAiConfig {
                complete_url: Box::new(|api_base: &str, model: &str| {
                    AzureAiDecisionsConfig.get_complete_url(api_base, model)
                }),
            },
            logging,
            global_drop_params: self.global_drop_params,
        };
        let deps = DecisionsDeps {
            clients: &mut clients,
            env: &env,
            prepare,
        };
        args.send(deps).await
    }
}
