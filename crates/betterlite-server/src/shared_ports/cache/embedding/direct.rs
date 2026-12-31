mod tests;

use std::collections::BTreeSet;
use std::sync::Arc;

use betterlite_config::types::{LiteLlmParams, ModelDeployment, ModelInfo};
use betterlite_core::operation::embedding::EmbeddingCall;
use betterlite_models::decisions::Json;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::resolution::{ResolutionRequest, resolve};
use betterlite_openai::chat::deployment::{ChatDeployment, Provider};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::{field_error, plain_error};
use betterlite_sdk::router_call_contract::error::GenericError;

use crate::app::inference::completion_target::{Client, CompletionError, SetupError};
use crate::routes::embeddings::vertex::calls;
use crate::server::chat_setup::entry::RowInputs;
use crate::server::chat_setup::resolution_context;
use crate::state::ServerState;

pub(crate) struct DirectEmbedding {
    gateway: Result<Arc<dyn EmbeddingCall>, SetupError>,
    rows: Arc<RowInputs>,
    providers: BTreeSet<String>,
}

impl DirectEmbedding {
    pub(crate) fn new(state: &ServerState, rows: Arc<RowInputs>) -> Self {
        let runtimes = state.embedding_runtimes();
        let gateway = Client::from_server(state).map(|direct| {
            calls(
                Arc::clone(&direct.calls.executor),
                state.shared.cache_reinit.deps.vertex.clone(),
                runtimes,
            )
        });
        let providers = state
            .shared
            .legacy_providers
            .handlers
            .iter()
            .map(|(name, _)| name.clone())
            .collect();
        Self {
            gateway,
            rows,
            providers,
        }
    }

    pub(super) fn pick(
        &self,
        args: &RequestMap,
        errors: &Client,
    ) -> Result<(ChatDeployment, Arc<dyn EmbeddingCall>), GenericError> {
        let Some(Json::Text(model)) = args.get("model") else {
            return Err(GenericError::from(field_error("model", "a string").class));
        };
        let gateway = self
            .gateway
            .as_ref()
            .map_err(|error| GenericError::from(plain_error(&error.to_string())))?;
        let deployment = self
            .deployment(model)
            .map_err(|error| GenericError::from(errors.deployment_error(model, error).class))?;
        Ok((deployment, Arc::clone(gateway)))
    }

    fn deployment(&self, model: &str) -> Result<ChatDeployment, CompletionError> {
        let rows = &self.rows;
        let current = rows.model_cost.load();
        let known_names = BTreeSet::new();
        let mut context = resolution_context(
            rows.globals.clone(),
            &current.catalog,
            &rows.environment,
            &known_names,
            &self.providers,
        );
        context.policies = ProviderPolicies::from(rows.model_cost.model_sets(&current));
        let entry = direct_model(model);
        let mut deployment = ChatDeployment::resolve_with(&entry, &rows.defaults, None, &context)?;
        if let Provider::Unsupported { model: wire } = &mut deployment.provider {
            let resolved = resolve(
                &ResolutionRequest {
                    model,
                    custom_llm_provider: None,
                    api_base: None,
                    api_key: None,
                },
                &context,
            )?;
            *wire = format!("{}/{}", resolved.provider.slug(), resolved.model);
        }
        Ok(deployment)
    }
}

fn direct_model(model: &str) -> ModelDeployment {
    ModelDeployment {
        model_name: model.to_owned(),
        litellm_params: LiteLlmParams {
            ssl_verify: None,
            model: Some(model.to_owned()),
            api_base: None,
            api_key: None,
            api_version: None,
            timeout: None,
            stream_timeout: None,
            max_retries: None,
            rpm: None,
            tpm: None,
            weight: None,
        },
        model_info: ModelInfo::default(),
    }
}
