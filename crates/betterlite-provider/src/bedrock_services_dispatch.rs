use crate::{
    bedrock_agent_dispatch::{self as agents, BedrockAgentResult, Surface, Transport},
    bedrock_interactive_dispatch::{
        self as interactive, BedrockInteractiveOperation as Leaf, BedrockInteractiveResult,
        error::BedrockInteractiveError, http::LeafTransport, passthrough, realtime_bridge,
        responses, search, vector_retrieve,
    },
    operation::ChatOperation,
    prepared::deployment::Deployment,
};
use betterlite_bedrock::{
    batch_call::transport::{ControlPlaneFactory, ControlPlaneTransport},
    batch_create::reply::BatchCreateReply,
    bedrock_model_capabilities::ModelInfoLookup,
    credentials::CredentialSource,
    file_content::HttpxBinaryResponseContent,
    model_routes::ParamMap,
    responses::request::FetchMode,
};
use betterlite_core::api::responses_provider_selection::prefixes::strip_responses_routing_prefix;
use betterlite_models::{
    identity::provider_id::ProviderId,
    params::{
        CallType, ChatParameters, ParameterError, ParameterMapping, ParameterPolicy,
        map_listed_parameters,
    },
    resolution::{
        ProviderIdentity, ResolutionContext, ResolutionError, ResolutionRequest, ResolvedModel,
        resolve,
    },
};
use betterlite_openai::{
    batches::records::BatchObject,
    files::records::{FileDeleted, FileObject},
    reasoning_models::DropParams,
    response_params::{bundled::BundledReasoningModels, capabilities::ResponsesCapabilities},
};
use betterlite_prompts::media::inline::RemoteMediaFetcher;
use futures_util::FutureExt as _;
use native::{Native, NativeError};
use secrecy::{ExposeSecret as _, SecretString};
use std::{convert::Infallible, error::Error, fmt, time::Duration};
use subtle::ConstantTimeEq as _;

pub mod composition;
mod files;
#[cfg(any(test, feature = "testing"))]
#[path = "bedrock_services_dispatch/fixtures/root.rs"]
pub mod fixtures;
mod media;
pub mod native;
mod tests;

// B010 selects the service family before the caller supplies the specific operation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BedrockServicesRequest;

#[derive(Clone)]
pub struct BedrockServicesPrepared {
    pub(crate) model: ResolvedModel,
    pub(crate) parameters: ParameterMapping,
}

impl fmt::Debug for BedrockServicesPrepared {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "BedrockServicesPrepared({:?})", self.model.provider)
    }
}

pub struct Options<'call> {
    pub supported: &'call [&'static str],
    pub call_type: CallType,
    pub params: &'call ChatParameters,
    pub policy: &'call ParameterPolicy,
}

#[derive(thiserror::Error)]
pub enum PrepareError {
    #[error("could not resolve Bedrock model")]
    Model(#[from] ResolutionError),
    #[error("the service requires a Bedrock deployment")]
    Provider,
    #[error("Responses API base conflicts with its resolved value")]
    ApiBaseConflict,
    #[error("Responses API key conflicts with its resolved value")]
    ApiKeyConflict,
    #[error("invalid Bedrock parameters")]
    Parameters(#[from] ParameterError),
}
impl fmt::Debug for PrepareError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

fn resolve_bedrock(
    request: &ResolutionRequest<'_>,
    context: &ResolutionContext<'_>,
) -> Result<ResolvedModel, PrepareError> {
    let model = resolve(request, context)?;
    if model.provider != ProviderIdentity::Known(ProviderId::Bedrock) {
        return Err(PrepareError::Provider);
    }
    Ok(model)
}

impl BedrockServicesRequest {
    pub fn prepare(
        request: &ResolutionRequest<'_>,
        context: &ResolutionContext<'_>,
        options: &Options<'_>,
    ) -> Result<BedrockServicesPrepared, PrepareError> {
        let model = resolve_bedrock(request, context)?;
        let parameters = map_listed_parameters(
            options.supported,
            &model.model,
            options.call_type,
            options.params,
            options.policy,
        )?;
        Ok(BedrockServicesPrepared { model, parameters })
    }
}

pub enum BedrockServicesResult {
    Uploaded(Box<FileObject>),
    Files(Vec<FileObject>),
    Deleted(FileDeleted),
    Content(Box<HttpxBinaryResponseContent>),
    Created(Box<BatchCreateReply>),
    Batch(Box<BatchObject>),
    Agent(Box<BedrockAgentResult>),
    Interactive(Box<BedrockInteractiveResult>),
}
impl fmt::Debug for BedrockServicesResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("BedrockServicesResult { .. }")
    }
}

pub struct ResponsesCall<'call, Capabilities> {
    pub request: ResolutionRequest<'call>,
    pub context: &'call ResolutionContext<'call>,
    pub aws: responses::AwsRequest<'call>,
    pub body: responses::BodyRequest<'call>,
    pub model_cost: &'call ParamMap,
    pub capabilities: &'call mut Capabilities,
    pub drop_params: DropParams,
    pub bundled: BundledReasoningModels,
    pub deadline: Duration,
    pub mode: FetchMode,
    pub transport: &'call dyn LeafTransport,
}

pub enum Operation<'call, Lookup, Capabilities, SessionError = Infallible>
where
    SessionError: Error + 'static,
{
    Native(Box<Native<'call, Lookup>>),
    Agent(
        Box<ChatOperation>,
        Surface,
        &'call Deployment,
        Transport<'call>,
    ),
    Responses(Box<ResponsesCall<'call, Capabilities>>),
    Passthrough(passthrough::RunFuture<'call>),
    Search(search::RunFuture<'call>),
    Vector(vector_retrieve::RunFuture<'call>),
    Realtime(realtime_bridge::RunFuture<'call, SessionError>),
}

#[derive(thiserror::Error)]
pub enum DispatchError<SessionError = Infallible>
where
    SessionError: Error + 'static,
{
    #[error("Bedrock service preparation failed")]
    Prepare(#[from] Box<PrepareError>),
    #[error("Bedrock file or batch operation failed")]
    Native(#[from] Box<NativeError>),
    #[error("Bedrock agent operation failed")]
    Agent(#[from] Box<agents::DispatchError>),
    #[error("Bedrock interactive operation failed")]
    Interactive(#[from] Box<BedrockInteractiveError<SessionError>>),
}

impl<SessionError: Error + 'static> fmt::Debug for DispatchError<SessionError> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

async fn run_responses<'call, Capabilities, SessionError, Fetcher>(
    call: Box<ResponsesCall<'call, Capabilities>>,
    fetcher: Fetcher,
) -> Result<BedrockServicesResult, DispatchError<SessionError>>
where
    Capabilities: ResponsesCapabilities + Send,
    SessionError: Error + Send + 'static,
    Fetcher: RemoteMediaFetcher + Send + Sync + 'call,
{
    let pending = *call;
    let resolved = resolve_bedrock(&pending.request, pending.context)
        .map_err(|error| DispatchError::Prepare(Box::new(error)))?;
    let (api_base, api_key) = resolved_auth(&pending.aws, &resolved)
        .map_err(|error| DispatchError::Prepare(Box::new(error)))?;
    let model = strip_responses_routing_prefix(&resolved.model);
    let operation = responses::Operation {
        aws: responses::AwsRequest {
            api_base,
            api_key,
            ..pending.aws
        },
        body: pending.body,
        model: Some(&model),
        model_cost: pending.model_cost,
        fetcher: (),
        capabilities: pending.capabilities,
        drop_params: pending.drop_params,
        bundled: pending.bundled,
        deadline: pending.deadline,
    };
    let run = media::bind(operation, pending.mode, fetcher).run(pending.transport);
    let answer = interactive::dispatch(Leaf::Responses(Box::pin(run)))
        .await
        .map_err(|error| DispatchError::Interactive(Box::new(error)))?;
    Ok(BedrockServicesResult::Interactive(Box::new(answer)))
}

fn resolved_auth<'model>(
    aws: &responses::AwsRequest<'_>,
    resolved: &'model ResolvedModel,
) -> Result<(Option<&'model str>, Option<&'model SecretString>), PrepareError> {
    let api_base = resolved.api_base.as_deref();
    if aws
        .api_base
        .is_some_and(|leaf_base| Some(leaf_base) != api_base)
    {
        return Err(PrepareError::ApiBaseConflict);
    }
    let api_key = resolved.api_key.as_ref();
    if let Some(leaf_key) = aws.api_key {
        let matches_resolved = api_key.is_some_and(|resolved_key| {
            bool::from(
                leaf_key
                    .expose_secret()
                    .as_bytes()
                    .ct_eq(resolved_key.expose_secret().as_bytes()),
            )
        });
        if !matches_resolved {
            return Err(PrepareError::ApiKeyConflict);
        }
    }
    Ok((api_base, api_key))
}

pub async fn dispatch<'call, Lookup, Capabilities, SessionError, Source, Client, Fetcher>(
    operation: Operation<'call, Lookup, Capabilities, SessionError>,
    source: &Source,
    client: &Client,
    fetcher: Fetcher,
) -> Result<BedrockServicesResult, DispatchError<SessionError>>
where
    Lookup: ModelInfoLookup,
    Capabilities: ResponsesCapabilities + Send,
    SessionError: Error + Send + 'static,
    Source: CredentialSource,
    Client: ControlPlaneTransport + ControlPlaneFactory,
    Fetcher: RemoteMediaFetcher + Send + Sync + 'call,
{
    let leaf = match operation {
        Operation::Native(call) => {
            return call
                .execute(source, client)
                .boxed()
                .await
                .map_err(|error| DispatchError::Native(Box::new(error)));
        }
        Operation::Agent(chat, surface, deployment, transport) => {
            let result = agents::dispatch(*chat, surface, deployment, transport)
                .boxed()
                .await
                .map_err(Box::new)?;
            return Ok(BedrockServicesResult::Agent(Box::new(result)));
        }
        Operation::Responses(call) => return run_responses(call, fetcher).await,
        Operation::Passthrough(run) => Leaf::Passthrough(run),
        Operation::Search(run) => Leaf::Search(run),
        Operation::Vector(run) => Leaf::VectorRetrieve(run),
        Operation::Realtime(run) => Leaf::RealtimeBridge(run),
    };
    let answer = interactive::dispatch(leaf).await.map_err(Box::new)?;
    Ok(BedrockServicesResult::Interactive(Box::new(answer)))
}
