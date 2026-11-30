use crate::completion::setup::{
    ModuleCredentials, global_credentials, openai_defaults, outbound_client, session_composition,
};
use async_trait::async_trait;
use betterlite_config::loader::startup::process_environment;
use betterlite_config::types::{LiteLlmParams, ModelDeployment, ModelInfo};
use betterlite_models::catalog::{BundledCatalog, ModelCatalog};
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;
use betterlite_openai::chat::deployment::{ChatDeployment, OpenAiDefaults};
use betterlite_openai::embedding::{
    EmbeddingInput, EmbeddingRecord, EmbeddingRequest, EmbeddingVector,
};
use betterlite_openai::openai_base_config::CatalogCapabilities;
use betterlite_openai::text_completion_execution::catalog::CompletionCatalog;
use betterlite_provider::operation::{EmbeddingOperation, OperationRequest, OperationResult};
use betterlite_provider::prepared::deployment::Deployment;
use betterlite_provider::provider::Provider;
use betterlite_rag::s3_vectors_workflow::dimension::{EmbedError, RagEmbedder};
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
// litellm.aembedding over the model-list stack, for the S3 Vectors workflow that embeds its chunks
pub(crate) struct WheelEmbedder {
    environment: BTreeMap<String, String>,
    known_model_names: BTreeSet<String>,
    custom_providers: BTreeSet<String>,
    catalog: Arc<ModelCatalog>,
    registry: JSONProviderRegistry,
    defaults: OpenAiDefaults,
    client: betterlite_http::proxy::ProxiedClient,
    capabilities: CatalogCapabilities,
    globals: GlobalCredentials,
}
impl WheelEmbedder {
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn build(wire: EmbeddingSettingsWire) -> Result<Self, EmbedderError> {
        let environment = process_environment();
        let client = outbound_client(&environment)
            .map_err(|error| EmbedderError::Message(error.to_string()))?;
        let catalog = BundledCatalog::default().get();
        let completion = CompletionCatalog::new(&catalog);
        let defaults = openai_defaults(&environment);
        Ok(Self {
            environment,
            known_model_names: BTreeSet::new(),
            custom_providers: BTreeSet::new(),
            catalog,
            registry: JSONProviderRegistry::load(),
            defaults,
            client,
            capabilities: CatalogCapabilities {
                chat_models: completion.chat_models,
                text_models: completion.text_models,
            },
            globals: global_credentials(&wire),
        })
    }
    #[cfg_attr(test, mutants::skip)]
    fn context(&self) -> ResolutionContext<'_> {
        ResolutionContext {
            catalog: &self.catalog,
            known_model_names: &self.known_model_names,
            custom_providers: &self.custom_providers,
            environment: &self.environment,
            registry: self.registry.clone(),
            policies: ProviderPolicies::default(),
            globals: self.globals.clone(),
        }
    }
    // the deployment a router entry would declare for this call's model and litellm.api_key
    #[cfg_attr(test, mutants::skip)]
    fn declared(&self, model: &str) -> ModelDeployment {
        ModelDeployment {
            model_name: model.to_owned(),
            litellm_params: LiteLlmParams {
                ssl_verify: None,
                model: Some(model.to_owned()),
                api_base: self.globals.api_base.clone(),
                api_key: self.globals.api_key.clone(),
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
    #[cfg_attr(test, mutants::skip)]
    fn deployment(&self, model: &str) -> Result<ChatDeployment, EmbedError> {
        ChatDeployment::resolve_with(&self.declared(model), &self.defaults, None, &self.context())
            .map_err(|error| failed(model, &error.to_string()))
    }
}
#[async_trait]
impl RagEmbedder for WheelEmbedder {
    #[cfg_attr(test, mutants::skip)]
    async fn embed(&self, model: &str, input: Vec<String>) -> Result<Vec<Vec<f64>>, EmbedError> {
        let deployment = self.deployment(model)?;
        let inputs = Deployment::from_chat(&deployment);
        let operation = embedding_operation(&deployment, &inputs, input);
        let composition = session_composition(&self.globals);
        let adapter = Provider::from_deployment(&deployment, &composition)
            .map_err(|error| failed(model, &error.to_string()))?;
        let prepared = adapter
            .prepare(&operation, &inputs, &self.capabilities)
            .map_err(|error| failed(model, &error.to_string()))?;
        let upstream = adapter
            .execute(&self.client, &prepared, &inputs)
            .await
            .map_err(|error| failed(model, &error.to_string()))?;
        let decoded = adapter
            .decode(&prepared, upstream)
            .map_err(|error| failed(model, &error.to_string()))?;
        let OperationResult::Embedding(response) = decoded else {
            return Err(failed(
                model,
                "the provider answered a different operation than the one sent",
            ));
        };
        response
            .data
            .iter()
            .map(|record| floats(record, model))
            .collect()
    }
}
#[cfg_attr(test, mutants::skip)]
fn embedding_operation(
    deployment: &ChatDeployment,
    inputs: &Deployment,
    input: Vec<String>,
) -> OperationRequest {
    let request = EmbeddingRequest {
        model: Some(deployment.litellm_model.clone()),
        input: EmbeddingInput::Texts(input),
        encoding_format: None,
        dimensions: None,
        user: None,
        passthrough: IndexMap::new(),
    };
    OperationRequest::Embedding(Box::new(EmbeddingOperation {
        model: inputs.model.clone(),
        request,
    }))
}
#[cfg_attr(test, mutants::skip)]
fn failed(model: &str, message: &str) -> EmbedError {
    EmbedError::Failed {
        model: model.to_owned(),
        message: message.to_owned(),
    }
}
// The embedding settings the ingest session sends: litellm.api_base and litellm.api_key.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct EmbeddingSettingsWire {
    pub(crate) api_base: Option<String>,
    pub(crate) api_key: Option<SecretString>,
}
impl ModuleCredentials for EmbeddingSettingsWire {
    #[cfg_attr(test, mutants::skip)]
    fn api_key(&self) -> Option<SecretString> {
        self.api_key
            .as_ref()
            .filter(|secret| !secret.expose_secret().is_empty())
            .cloned()
    }
    #[cfg_attr(test, mutants::skip)]
    fn api_base(&self) -> Option<String> {
        self.api_base.clone().filter(|text| !text.is_empty())
    }
}
#[derive(Debug, thiserror::Error)]
pub(crate) enum EmbedderError {
    #[error("{0}")]
    Message(String),
}
#[cfg_attr(test, mutants::skip)]
fn floats(record: &EmbeddingRecord, model: &str) -> Result<Vec<f64>, EmbedError> {
    match &record.embedding {
        EmbeddingVector::Floats(numbers) => numbers
            .iter()
            .map(|number| {
                number
                    .as_f64()
                    .ok_or_else(|| failed(model, "an embedding value does not fit a float"))
            })
            .collect(),
        EmbeddingVector::Base64(_) => {
            Err(failed(model, "the provider answered a base64 embedding"))
        }
    }
}
