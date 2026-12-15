use super::{
    BedrockServicesPrepared, BedrockServicesResult as Output,
    composition::{CreateInputs, UploadInputs, create, upload},
    files,
};
use betterlite_bedrock::{
    batch_call::{
        async_status::{AsyncStatusCall, retrieve_async_status},
        cancel::{CancelBatchCall, cancel_batch},
        error::BatchCallError,
        logging::CallLogger,
        status::{JobStatusCall, retrieve_model_job_status},
        transport::{
            ControlPlaneFactory, ControlPlaneReply, ControlPlaneRequest, ControlPlaneTransport,
        },
    },
    batch_create::BatchCreateError,
    batch_records::error::BatchRecordsError,
    batch_status::{
        decode::decode_batch_status,
        error::BatchStatusError,
        request::{RetrieveRequest, retrieve_signed_request},
    },
    bedrock_embedding_io::transport::{ClientFactory, TransferError},
    bedrock_model_capabilities::ModelInfoLookup,
    credentials::CredentialSource,
    embedding_jobs::{logging::StatusLogger, status::StatusServices, transport::StatusTransport},
    file_content::FileContentError,
    request_policy::Params,
    s3_listing::{S3ListingError, requests::S3FilesRequest},
};
use betterlite_models::params::ParameterError;
use betterlite_openai::batches::records::BatchObject;
use futures_util::{FutureExt as _, future::BoxFuture};
use std::{fmt, num::NonZeroUsize};

pub enum FileAction<'call> {
    Content(&'call str),
    Delete(&'call str),
    List {
        purpose: Option<&'call str>,
        max_pages: NonZeroUsize,
    },
}

// Async invocations use the embedding runtime and its own client factory.
pub struct AsyncJob<'call>(BoxFuture<'call, Result<Output, NativeError>>);

impl<'call> AsyncJob<'call> {
    #[must_use]
    pub fn status<Source, Factory>(
        call: AsyncStatusCall<'call>,
        services: &'call StatusServices<'call, Source, Factory>,
        logger: Option<&'call mut StatusLogger<'call>>,
    ) -> Self
    where
        Source: CredentialSource,
        Factory: ClientFactory + Sync,
        Factory::Client: StatusTransport,
    {
        let pending = async move {
            let batch = retrieve_async_status(call, services, logger).await?;
            Ok(Output::Batch(Box::new(batch)))
        };
        Self(pending.boxed())
    }
}

pub enum Native<'call, Lookup> {
    Upload(BedrockServicesPrepared, UploadInputs<'call, Lookup>),
    Metadata,
    Files(S3FilesRequest<'call>, FileAction<'call>, &'call Params),
    Create(BedrockServicesPrepared, CreateInputs<'call>),
    Retrieve(RetrieveRequest<'call>, i64),
    AsyncStatus(AsyncJob<'call>),
    Status(JobStatusCall<'call>, Option<&'call mut CallLogger<'call>>),
    Cancel(CancelBatchCall<'call>, Option<&'call mut CallLogger<'call>>),
    ListBatches,
}

#[derive(thiserror::Error)]
pub enum NativeError {
    #[error("could not prepare the upload")]
    Upload(#[from] BatchRecordsError),
    #[error("S3 file request failed")]
    Listing(#[from] S3ListingError),
    #[error("could not retrieve the file content")]
    Content(#[from] FileContentError),
    #[error("invalid S3 signed header")]
    Header,
    #[error("request-supplied S3 endpoint is not allowed")]
    EndpointOverride,
    #[error("S3 page limit exceeded")]
    PageLimit,
    #[error("invalid Bedrock parameters")]
    Parameters(#[from] ParameterError),
    #[error("Bedrock batch creation failed")]
    Create(#[from] BatchCreateError),
    #[error("Bedrock batch retrieval failed")]
    Retrieve(#[from] BatchStatusError),
    #[error("Bedrock job call failed")]
    Job(#[from] BatchCallError),
    #[error("Bedrock does not support listing batches")]
    ListUnsupported { status: u16 },
    #[error("service transfer failed")]
    Transport(#[from] TransferError),
    #[error("service rejected the request")]
    Rejected(ControlPlaneReply),
}

impl fmt::Debug for NativeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl<Lookup: ModelInfoLookup> Native<'_, Lookup> {
    pub(super) async fn execute<Source, Client>(
        self,
        source: &Source,
        client: &Client,
    ) -> Result<Output, NativeError>
    where
        Source: CredentialSource,
        Client: ControlPlaneTransport + ControlPlaneFactory,
    {
        let batch = match self {
            Self::Metadata => {
                return Err(NativeError::Listing(S3ListingError::RetrievalUnsupported));
            }
            Self::Files(mut request, action, headers) => {
                return files::execute(&mut request, action, headers, source, client)
                    .boxed()
                    .await;
            }
            Self::Upload(prepared, inputs) => {
                return upload(prepared, inputs, source, client).await;
            }
            Self::Create(prepared, inputs) => {
                return create(prepared, inputs, source, client).await;
            }
            Self::Retrieve(input, now) => retrieve(input, now, source, client).await?,
            Self::AsyncStatus(job) => return job.0.await,
            Self::Status(call, logger) => {
                retrieve_model_job_status(call, source, client, logger).await?
            }
            Self::Cancel(call, logger) => cancel_batch(call, source, client, logger).await?,
            Self::ListBatches => return Err(NativeError::ListUnsupported { status: 400 }),
        };
        Ok(Output::Batch(Box::new(batch)))
    }
}

async fn retrieve<Source, Client>(
    input: RetrieveRequest<'_>,
    now: i64,
    source: &Source,
    client: &Client,
) -> Result<BatchObject, NativeError>
where
    Source: CredentialSource,
    Client: ControlPlaneTransport,
{
    let get = retrieve_signed_request(input, |settings, region| {
        source.resolve(settings.clone(), region.to_owned())
    })
    .await?;
    let request = ControlPlaneRequest {
        method: get.method,
        url: get.url,
        headers: get.headers,
        body: get.body,
    };
    let reply = client.send(request).await?;
    Ok(decode_batch_status(&reply.body, reply.status, now)?)
}
