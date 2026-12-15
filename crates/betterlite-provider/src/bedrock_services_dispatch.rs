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
    responses::request::FetchMode,
};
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
    response_params::capabilities::ResponsesCapabilities,
};
use betterlite_prompts::media::inline::RemoteMediaFetcher;
use futures_util::FutureExt as _;
use native::{Native, NativeError};
use std::{convert::Infallible, error::Error, fmt};

mod files;
#[cfg(any(test, feature = "testing"))]
pub mod fixtures;
mod media;
pub mod native;
mod tests;

// B010 selects the service family before the caller supplies the specific operation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BedrockServicesRequest;

#[derive(Clone)]
pub struct BedrockServicesPrepared(pub Box<ResolvedService>);

#[derive(Clone)]
pub struct ResolvedService {
    pub model: ResolvedModel,
    pub parameters: ParameterMapping,
}

impl fmt::Debug for BedrockServicesPrepared {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BedrockServicesPrepared")
            .field("provider", &self.0.model.provider)
            .finish_non_exhaustive()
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
    #[error("invalid Bedrock parameters")]
    Parameters(#[from] ParameterError),
}
impl fmt::Debug for PrepareError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl BedrockServicesRequest {
    pub fn prepare(
        request: &ResolutionRequest<'_>,
        context: &ResolutionContext<'_>,
        options: &Options<'_>,
    ) -> Result<BedrockServicesPrepared, PrepareError> {
        let model = resolve(request, context)?;
        if model.provider != ProviderIdentity::Known(ProviderId::Bedrock) {
            return Err(PrepareError::Provider);
        }
        let parameters = map_listed_parameters(
            options.supported,
            &model.model,
            options.call_type,
            options.params,
            options.policy,
        )?;
        let service = ResolvedService { model, parameters };
        Ok(BedrockServicesPrepared(Box::new(service)))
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
    Responses(
        Box<responses::Operation<'call, (), Capabilities>>,
        FetchMode,
        &'call dyn LeafTransport,
    ),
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
    #[error("Bedrock parameters could not be encoded")]
    Encoding(#[from] serde_json::Error),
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
        Operation::Responses(call, mode, transport) => {
            let bound = media::bind(*call, mode, fetcher);
            Leaf::Responses(Box::pin(bound.run(transport)))
        }
        Operation::Passthrough(run) => Leaf::Passthrough(run),
        Operation::Search(run) => Leaf::Search(run),
        Operation::Vector(run) => Leaf::VectorRetrieve(run),
        Operation::Realtime(run) => Leaf::RealtimeBridge(run),
    };
    let answer = interactive::dispatch(leaf).await.map_err(Box::new)?;
    Ok(BedrockServicesResult::Interactive(Box::new(answer)))
}
