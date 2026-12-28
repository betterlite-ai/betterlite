use crate::anthropic_dispatch::gateway::{logging, runtime::AnthropicRuntime};
use crate::azure_dispatch::call::Composition;
use crate::bedrock_dispatch::runtime::{BedrockRuntime, identity};
use crate::enterprise_ml_dispatch::{sagemaker::Tokenizer, transport::AwsCredentials};
use crate::prepared::body::convert;
use async_trait::async_trait;
use betterlite_bedrock::aws_settings::sources::Credentials;
use betterlite_bedrock::bedrock_embedding_io::credentials::ManagedRegionWorker;
use betterlite_bedrock::credentials::error::CredentialError as AwsError;
use betterlite_bedrock::signing::executor::AwsSigningExecutor;
use betterlite_config::sections::bedrock_settings::AwsSettings;
use betterlite_context::owned_parameter_names::owned_names;
use betterlite_core::operation::embedding::{EmbeddingCallInput, EmbeddingResult};
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_models::{catalog::ModelCatalog, params::classification::RESERVED_PARAMETER_NAMES};
use betterlite_openai::chat::deployment::{ChatDeployment as Row, Provider as DeploymentProvider};
use betterlite_openai::chat::{ChatRequest, deployment::request_params::merged_request};
use betterlite_openai::compatible_wire::header_map;
use betterlite_openai::embedding::{EmbeddingError as Error, EmbeddingInput, EmbeddingResponse};
use betterlite_openai::openai_base_config::Headers;
use betterlite_prompts::arguments::json::{Json, Object};
use chrono::{DateTime, Utc};
use http::HeaderMap;
use std::{error::Error as Cause, io, slice, time::Instant};
use thiserror::Error as ThisError;
use tokio::sync::OnceCell;
type Reply = Result<EmbeddingResponse, Error>;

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
pub enum Adapter {
    Foundry,
    Bedrock,
    Sagemaker,
    HuggingFace,
}
struct Call<'call> {
    shared: &'call AnthropicRuntime,
    aws: &'call BedrockRuntime,
    deployment: &'call Row,
    client: &'call ProxiedClient,
    model: &'call str,
    input: &'call EmbeddingInput,
    base: Option<&'call str>,
    options: Object,
    headers: Headers,
}
impl Adapter {
    #[must_use]
    pub fn select<'row>(row: &'row Row, catalog: &ModelCatalog) -> Option<(Self, &'row str)> {
        let DeploymentProvider::Unsupported { model } = &row.provider else {
            return None;
        };
        match model.split_once('/') {
            Some(("azure_ai", name)) => Some((Self::Foundry, name)),
            Some(("bedrock", name)) => Some((Self::Bedrock, name)),
            Some(("sagemaker", name)) => Some((Self::Sagemaker, name)),
            Some(("huggingface", name)) => Some((Self::HuggingFace, name)),
            None if catalog.metadata(model)?.provider == "bedrock" => Some((Self::Bedrock, model)),
            _ => None,
        }
    }
    pub async fn embed(
        self,
        model: &str,
        input: &EmbeddingCallInput<'_>,
        context: Context<'_>,
    ) -> Result<EmbeddingResult, Error> {
        let started = Instant::now();
        let mut call = prepare(model, input, &context)?;
        let shared = call.shared;
        let decoded;
        if !matches!(self, Self::Foundry)
            && let EmbeddingInput::TokenLists(lists) = call.input
        {
            let texts = lists
                .iter()
                .map(|ids| shared.engine.decode(ids))
                .collect::<Result<_, _>>()
                .map_err(|_error| invalid("input"))?;
            decoded = EmbeddingInput::Texts(texts);
            call.input = &decoded;
        }
        let now = DateTime::<Utc>::from((call.aws.sources.now)()).fixed_offset();
        let id = (shared.new_id)();
        let logged = logging::state(&logging::TracingSink, &shared.redactor, model, &id, now);
        let (mut state, env) = logged.map_err(internal)?;
        "aembedding".clone_into(&mut state.call_type);
        let mut log = LogContext {
            state: &mut state,
            env: &env,
        };
        let mut upstream_headers = HeaderMap::new();
        let response = match self {
            Self::Sagemaker => sagemaker::embed(call).await?,
            Self::Bedrock => bedrock::embed(call, context.workers, &mut log).await?,
            Self::HuggingFace => huggingface::embed(call, &mut log).await?,
            Self::Foundry => foundry::embed(call, context.azure, &mut upstream_headers).await?,
        };
        Ok(EmbeddingResult {
            response,
            upstream_headers,
            upstream_time: started.elapsed(),
        })
    }
}
fn prepare<'call>(
    model: &'call str,
    input: &'call EmbeddingCallInput<'_>,
    context: &Context<'call>,
) -> Result<Call<'call>, Error> {
    let deployment = &input.deployment;
    let missing = || unavailable(deployment);
    let shared = context.shared.ok_or_else(missing)?;
    let runtime = shared.bedrock.as_ref().ok_or_else(missing)?;
    let mut defaults: ChatRequest = serde_json::from_str(r#"{"messages":[]}"#).map_err(internal)?;
    let mut fields: Object = convert(merged_request(deployment, &defaults)).map_err(internal)?;
    let body = |source| Error::Body { source };
    defaults.passthrough.clone_from(&input.request.passthrough);
    let extra = "extra_headers";
    if let Some(value) = defaults.passthrough.shift_remove(extra) {
        defaults.supplied_headers().map_err(body)?;
        defaults.passthrough.insert(extra.to_owned(), value);
        defaults.extra_headers().map_err(body)?;
    }
    let headers = defaults.supplied_headers().map_err(body)?;
    fields.extend(convert::<_, Object>(input.request).map_err(internal)?);
    for name in owned_names() {
        fields.shift_remove(&name);
    }
    let controls = "azure_ad_token mock_tool_calls default_headers deployment_id stream headers";
    fields.retain(|name, value| {
        !matches!(value, Json::Null)
            && !name.starts_with("_litellm_")
            && !name.starts_with("aws_")
            && !RESERVED_PARAMETER_NAMES.contains(&name.as_str())
            && !controls.split_whitespace().any(|key| key == name)
    });
    Ok(Call {
        deployment,
        shared,
        aws: runtime,
        client: context.client,
        model,
        input: &input.request.input,
        base: Some(deployment.api_base.as_str()).filter(|base| !base.is_empty()),
        options: fields,
        headers: headers.unwrap_or_default(),
    })
}
impl<'call> Call<'call> {
    fn texts(&self) -> Result<&'call [String], Error> {
        match self.input {
            EmbeddingInput::Text(text) => Ok(slice::from_ref(text)),
            EmbeddingInput::Texts(texts) => Ok(texts),
            EmbeddingInput::Tokens(_) | EmbeddingInput::TokenLists(_) => Err(invalid("input")),
        }
    }
    fn credentials(&self) -> Result<Identity<'call>, Error> {
        let runtime = self.aws;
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
    async fn resolve(&self, _: AwsSettings, region: String) -> Result<Credentials, AwsError> {
        self.runtime
            .credentials
            .resolve_with_region(self.settings, Some(&region))
            .await
    }
}
fn unavailable(deployment: &Row) -> Error {
    Error::UnsupportedProvider {
        model: deployment.litellm_model.clone(),
    }
}
fn invalid(name: &str) -> Error {
    Error::Unsupported {
        name: name.to_owned(),
    }
}
fn refused(status: u16, headers: HeaderMap) -> Error {
    Error::Provider {
        response: Box::new(UpstreamResponse {
            status,
            headers,
            body: Vec::new(),
        }),
    }
}
#[derive(Debug, ThisError)]
#[error("the embedding adapter failed")]
struct Failure<E>(#[source] E);
fn internal<E>(error: E) -> Error
where
    E: Cause + Send + Sync + 'static,
{
    Error::Decode {
        source: serde_json::Error::io(io::Error::other(Failure(error))),
    }
}
