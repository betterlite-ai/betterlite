use crate::anthropic_dispatch::gateway::{logging, runtime::AnthropicRuntime};
use crate::enterprise_ml_dispatch::{sagemaker::Tokenizer, transport::AwsCredentials};
use crate::prepared::body::convert;
use crate::{azure_dispatch::call::Composition, bedrock_dispatch::runtime::BedrockRuntime};
use async_trait::async_trait;
use betterlite_bedrock::aws_settings::sources::Credentials;
use betterlite_bedrock::bedrock_embedding_io::credentials::ManagedRegionWorker;
use betterlite_bedrock::credentials::error::CredentialError as AwsError;
use betterlite_bedrock::signing::executor::AwsSigningExecutor;
use betterlite_config::sections::deployment_request_params::EmbeddingDefaults;
use betterlite_config::sections::{bedrock_settings::AwsSettings, model_hub_credentials::Inner};
use betterlite_context::owned_parameter_names::owned_names;
use betterlite_core::api::rerank_provider_plan::dispatch::provider_failure;
use betterlite_core::operation::embedding::{EmbeddingCallInput as Input, EmbeddingResult};
use betterlite_error::dispatch::{DispatchInput, dispatch};
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::resolution::{CatalogTables, inferred::inferred_provider};
use betterlite_models::{params::classification::RESERVED_PARAMETER_NAMES, source::CatalogStore};
use betterlite_openai::chat::deployment::{ChatDeployment as Row, Provider as DeploymentProvider};
use betterlite_openai::chat::{ChatRequest, deployment::request_params::merged_request};
use betterlite_openai::embedding::{EmbeddingError as Error, EmbeddingInput, EmbeddingResponse};
use betterlite_openai::{compatible_wire::header_map, openai_base_config::Headers};
use betterlite_prompts::arguments::json::{Json, Object};
use chrono::{DateTime, Utc};
use http::HeaderMap;
use secrecy::SecretString;
use std::{error::Error as Cause, io, slice, sync::Arc, time::Instant};
use thiserror::Error as ThisError;
use tokio::sync::OnceCell;
type Reply = Result<EmbeddingResponse, Error>;
type Answer = Result<EmbeddingResult, Error>;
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
    pub settings: &'call AwsSettings,
    pub token: Option<&'call SecretString>,
    pub hub: &'call Inner,
    pub defaults: &'call EmbeddingDefaults,
}
pub enum Adapter {
    Foundry,
    Bedrock,
    Sagemaker,
    HuggingFace,
}
struct Call<'call> {
    shared: &'call AnthropicRuntime,
    aws: Identity<'call>,
    deployment: &'call Row,
    context: &'call Context<'call>,
    model: &'call str,
    input: &'call EmbeddingInput,
    base: Option<&'call str>,
    options: Object,
    headers: Headers,
}
impl Adapter {
    #[must_use]
    pub fn select<'row>(row: &'row Row, catalog: &Arc<CatalogStore>) -> Option<(Self, &'row str)> {
        let DeploymentProvider::Unsupported { model } = &row.provider else {
            return None;
        };
        Self::named(model, catalog)
    }
    #[must_use]
    pub fn named<'row>(model: &'row str, catalog: &Arc<CatalogStore>) -> Option<(Self, &'row str)> {
        match model.split_once('/') {
            Some(("azure_ai", name)) => Some((Self::Foundry, name)),
            Some(("bedrock", name)) => Some((Self::Bedrock, name)),
            Some(("sagemaker", name)) => Some((Self::Sagemaker, name)),
            Some(("huggingface", name)) => Some((Self::HuggingFace, name)),
            None => {
                let tables = CatalogTables::new(Arc::clone(catalog));
                let provider = inferred_provider(model, &tables.context(&catalog.load()))?;
                (provider.slug() == "bedrock").then_some((Self::Bedrock, model))
            }
            _ => None,
        }
    }
    pub async fn embed(self, model: &str, input: &Input<'_>, context: Context<'_>) -> Answer {
        let started = Instant::now();
        let mut call = prepare((model, input), &context)?;
        let shared = call.shared;
        let decoded;
        if !matches!(self, Self::Foundry)
            && let EmbeddingInput::TokenLists(lists) = call.input
        {
            let texts: Result<_, _> = lists.iter().map(|ids| shared.engine.decode(ids)).collect();
            decoded = EmbeddingInput::Texts(texts.map_err(|_error| invalid("input"))?);
            call.input = &decoded;
        }
        let now = DateTime::<Utc>::from((call.aws.0.sources.now)()).fixed_offset();
        let id = (shared.new_id)();
        let logged = logging::state(&logging::TracingSink, &shared.redactor, model, &id, now);
        let (state, env) = &mut logged.map_err(internal)?;
        "aembedding".clone_into(&mut state.call_type);
        let (mut log, mut upstream_headers) = (LogContext { state, env }, HeaderMap::new());
        let response = match self {
            Self::Sagemaker => sagemaker::embed(call).await?,
            Self::Bedrock => bedrock::embed(call, context.workers, &mut log).await?,
            Self::HuggingFace => huggingface::embed(call, &mut log).await?,
            Self::Foundry => foundry::embed(call, &mut upstream_headers).await?,
        };
        Ok(EmbeddingResult {
            response,
            upstream_headers,
            upstream_time: started.elapsed(),
        })
    }
}
const EXTRA: &str = "extra_headers";
const SKIP: &str = "azure_ad_token mock_tool_calls default_headers deployment_id stream headers";
fn prepare<'call>(
    (model, input): (&'call str, &'call Input<'_>),
    context: &'call Context<'call>,
) -> Result<Call<'call>, Error> {
    let deployment = &input.deployment;
    let missing = || unavailable(deployment);
    let shared = context.shared.ok_or_else(missing)?;
    let runtime = shared.bedrock.as_ref().ok_or_else(missing)?;
    let (options, headers) = parameters(input, &context.defaults.0)?;
    Ok(Call {
        deployment,
        shared,
        aws: Identity(runtime, context.settings),
        context,
        model,
        input: &input.request.input,
        base: Some(deployment.api_base.as_str()).filter(|base| !base.is_empty()),
        options,
        headers,
    })
}
fn parameters(input: &Input<'_>, configured: &JsonObject) -> Result<(Object, Headers), Error> {
    let mut defaults: ChatRequest = serde_json::from_str(r#"{"messages":[]}"#).map_err(internal)?;
    let mut fields: Object =
        convert(merged_request(&input.deployment, &defaults)).map_err(internal)?;
    let body = |source| Error::Body { source };
    fields.extend(convert::<_, Object>(configured).map_err(internal)?);
    let supplied = convert::<_, Object>(input.request)
        .map_err(internal)?
        .into_iter();
    fields.extend(supplied.filter(|(_, value)| *value != Json::Null));
    for key in ["headers", EXTRA] {
        if let Some(value) = fields.shift_remove(key) {
            let header = convert(value).map_err(internal)?;
            defaults.passthrough.insert(key.to_owned(), header);
        }
    }
    if let Some(value) = defaults.passthrough.shift_remove(EXTRA) {
        defaults.supplied_headers().map_err(body)?;
        defaults.passthrough.insert(EXTRA.to_owned(), value);
        defaults.extra_headers().map_err(body)?;
    }
    let headers = defaults.supplied_headers().map_err(body)?;
    let owned = owned_names();
    fields.retain(|name, value| {
        !matches!(value, Json::Null)
            && !owned.contains(name)
            && !name.starts_with("_litellm_")
            && !name.starts_with("aws_")
            && !RESERVED_PARAMETER_NAMES.contains(&name.as_str())
            && !SKIP.split_whitespace().any(|key| key == name)
    });
    Ok((fields, headers.unwrap_or_default()))
}
impl<'call> Call<'call> {
    fn texts(&self) -> Result<&'call [String], Error> {
        match self.input {
            EmbeddingInput::Text(text) => Ok(slice::from_ref(text)),
            EmbeddingInput::Texts(texts) => Ok(texts),
            EmbeddingInput::Tokens(_) | EmbeddingInput::TokenLists(_) => Err(invalid("input")),
        }
    }
}
#[derive(Clone, Copy)]
struct Identity<'aws>(&'aws BedrockRuntime, &'aws AwsSettings);
#[async_trait]
impl AwsCredentials for Identity<'_> {
    async fn resolve(&self, _: AwsSettings, region: String) -> Result<Credentials, AwsError> {
        let aws = &self.0.credentials;
        aws.resolve_with_region(self.1, Some(&region)).await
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
fn classify(runtime: &AnthropicRuntime, provider: &str, status: u16, message: &str) -> u16 {
    let raw = provider_failure(status, message, "", provider, "");
    let input = DispatchInput::Raw(Box::new(raw));
    dispatch(&input, &runtime.redactor).metadata().status_code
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
#[must_use]
pub fn internal<E>(error: E) -> Error
where
    E: Cause + Send + Sync + 'static,
{
    Error::Decode {
        source: serde_json::Error::io(io::Error::other(Failure(error))),
    }
}
