use std::{io, slice};
use tokio::sync::OnceCell;

use crate::anthropic_dispatch::gateway::{
    logging::{self, TracingSink},
    runtime::AnthropicRuntime,
};
use crate::azure_dispatch::call::Composition;
use crate::bedrock_dispatch::runtime::{BedrockRuntime, identity};
use crate::enterprise_ml_dispatch::transport::AwsCredentials;
use crate::prepared::body::convert;
use async_trait::async_trait;
use betterlite_bedrock::aws_settings::sources::Credentials;
use betterlite_bedrock::bedrock_embedding_io::credentials::ManagedRegionWorker;
use betterlite_bedrock::credentials::error::CredentialError;
use betterlite_bedrock::signing::executor::AwsSigningExecutor;
use betterlite_config::sections::bedrock_settings::AwsSettings;
use betterlite_context::owned_parameter_names::owned_names;
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_models::params::classification::RESERVED_PARAMETER_NAMES;
use betterlite_openai::chat::deployment::{ChatDeployment, Provider as DeploymentProvider};
use betterlite_openai::embedding::{
    EmbeddingError, EmbeddingInput, EmbeddingRequest, EmbeddingResponse,
};
use betterlite_openai::openai_base_config::Headers;
use betterlite_prompts::arguments::json::{Json, Object};
use chrono::{DateTime, Utc};
use http::HeaderMap;
use thiserror::Error;

mod bedrock;
mod foundry;
mod huggingface;
mod sagemaker;

#[derive(Default)]
pub struct Workers {
    region: OnceCell<ManagedRegionWorker>,
    signing: AwsSigningExecutor,
}
pub struct Context<'call> {
    pub client: &'call ProxiedClient,
    pub shared: Option<&'call AnthropicRuntime>,
    pub azure: &'call Composition,
    pub workers: &'call Workers,
}
#[derive(Clone, Copy)]
pub enum Adapter {
    Foundry,
    Bedrock,
    Sagemaker,
    HuggingFace,
}
struct Call<'call> {
    deployment: &'call ChatDeployment,
    client: &'call ProxiedClient,
    model: &'call str,
    input: &'call EmbeddingInput,
    base: Option<&'call str>,
    options: Object,
    headers: Headers,
}
impl Adapter {
    #[must_use]
    pub fn select(deployment: &ChatDeployment) -> Option<(Self, &str)> {
        let DeploymentProvider::Unsupported { model } = &deployment.provider else {
            return None;
        };
        let (slug, name) = model.split_once('/')?;
        let adapter = match slug {
            "azure_ai" => Self::Foundry,
            "bedrock" => Self::Bedrock,
            "sagemaker" => Self::Sagemaker,
            "huggingface" => Self::HuggingFace,
            _ => return None,
        };
        Some((adapter, name))
    }
    pub async fn embed(
        self,
        model: &str,
        deployment: &ChatDeployment,
        request: &EmbeddingRequest,
        context: Context<'_>,
    ) -> Result<EmbeddingResponse, EmbeddingError> {
        let call = prepare(model, deployment, request, context.client)?;
        let shared = || context.shared.ok_or_else(|| unavailable(deployment));
        match self {
            Self::Foundry => foundry::embed(call, context.azure).await,
            Self::Sagemaker => sagemaker::embed(call, shared()?).await,
            Self::Bedrock | Self::HuggingFace => {
                let services = shared()?;
                let aws = services
                    .bedrock
                    .as_ref()
                    .ok_or_else(|| unavailable(deployment))?;
                let now = DateTime::<Utc>::from((aws.sources.now)()).fixed_offset();
                let id = (services.new_id)();
                let (mut state, env) =
                    logging::state(&TracingSink, &services.redactor, model, &id, now)
                        .map_err(internal)?;
                "aembedding".clone_into(&mut state.call_type);
                let mut log = LogContext {
                    state: &mut state,
                    env: &env,
                };
                if matches!(self, Self::Bedrock) {
                    bedrock::embed(call, services, context.workers, &mut log).await
                } else {
                    huggingface::embed(call, services, context.azure, &mut log).await
                }
            }
        }
    }
}

fn prepare<'call>(
    model: &'call str,
    deployment: &'call ChatDeployment,
    request: &'call EmbeddingRequest,
    client: &'call ProxiedClient,
) -> Result<Call<'call>, EmbeddingError> {
    let mut headers = Headers::new();
    for key in ["headers", "extra_headers"] {
        if let Some(value) = request.passthrough.get(key) {
            let entries: Option<Headers> = serde_json::from_value(value.clone())
                .map_err(|source| EmbeddingError::Body { source })?;
            headers.extend(entries.unwrap_or_default());
        }
    }
    let mut fields: Object = convert(request).map_err(internal)?;
    let excluded = "azure_ad_token mock_tool_calls default_headers deployment_id";
    let owned = owned_names();
    let reserved = RESERVED_PARAMETER_NAMES
        .iter()
        .copied()
        .chain(excluded.split_whitespace());
    for name in reserved.chain(owned.iter().map(String::as_str)) {
        fields.shift_remove(name);
    }
    fields.retain(|name, value| {
        !matches!(value, Json::Null) && !name.starts_with("_litellm_") && !name.starts_with("aws_")
    });
    Ok(Call {
        deployment,
        client,
        model,
        input: &request.input,
        base: Some(deployment.api_base.as_str()).filter(|base| !base.is_empty()),
        options: fields,
        headers,
    })
}

impl<'call> Call<'call> {
    fn texts(&self) -> Result<&'call [String], EmbeddingError> {
        match self.input {
            EmbeddingInput::Text(text) => Ok(slice::from_ref(text)),
            EmbeddingInput::Texts(texts) => Ok(texts),
            EmbeddingInput::Tokens(_) | EmbeddingInput::TokenLists(_) => {
                Err(EmbeddingError::Unsupported {
                    name: String::from("input (expected text)"),
                })
            }
        }
    }
    fn credentials<'aws>(
        &self,
        shared: &'aws AnthropicRuntime,
    ) -> Result<Identity<'aws>, EmbeddingError> {
        let runtime = shared
            .bedrock
            .as_ref()
            .ok_or_else(|| unavailable(self.deployment))?;
        let settings = identity(&runtime.ids, Some(&self.deployment.model_id))
            .and_then(|index| runtime.settings.deployments.get(index))
            .ok_or_else(|| unavailable(self.deployment))?;
        Ok(Identity { runtime, settings })
    }
}
struct Identity<'aws> {
    runtime: &'aws BedrockRuntime,
    settings: &'aws AwsSettings,
}

// Only the selected deployment may supply signing credentials or choose the AWS endpoint.
#[async_trait]
impl AwsCredentials for Identity<'_> {
    async fn resolve(
        &self,
        _settings: AwsSettings,
        region: String,
    ) -> Result<Credentials, CredentialError> {
        self.runtime
            .credentials
            .resolve_with_region(self.settings, Some(&region))
            .await
    }
}

fn unavailable(deployment: &ChatDeployment) -> EmbeddingError {
    EmbeddingError::UnsupportedProvider {
        model: deployment.litellm_model.clone(),
    }
}

fn refused(status: u16) -> EmbeddingError {
    EmbeddingError::Provider {
        response: Box::new(UpstreamResponse {
            status,
            headers: HeaderMap::new(),
            body: Vec::new(),
        }),
    }
}
#[derive(Debug, Error)]
#[error("the embedding adapter failed")]
struct Failure<E>(#[source] E);

fn internal<E>(error: E) -> EmbeddingError
where
    E: std::error::Error + Send + Sync + 'static,
{
    EmbeddingError::Decode {
        source: serde_json::Error::io(io::Error::other(Failure(error))),
    }
}
