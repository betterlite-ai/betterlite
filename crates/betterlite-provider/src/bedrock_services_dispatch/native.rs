use super::{BedrockServicesResult as Output, files};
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
    batch_create::{
        BatchCreateError,
        reply::{OriginalBatchRequest, create_batch_reply},
        request::{build::CreateBatchInput, sign::transform_create_batch_request},
    },
    batch_records::{
        error::BatchRecordsError,
        jsonl::BatchRecordContext,
        upload::{CreateFileRequest, transform_create_file_request},
    },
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
    s3_listing::{
        S3ListingError,
        requests::{S3FilesRequest, retrieve_file},
    },
    s3_signing::{S3SigningError, file_object::transform_create_file_response},
};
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
    Upload(
        CreateFileRequest<'call>,
        BatchRecordContext<'call, Lookup>,
        i64,
    ),
    Metadata,
    Files(S3FilesRequest<'call>, FileAction<'call>),
    Create(
        CreateBatchInput<'call>,
        Box<OriginalBatchRequest>,
        &'call (dyn Fn() -> i64 + Sync),
    ),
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
    #[error("could not read upload metadata")]
    Metadata(#[from] S3SigningError),
    #[error("S3 file request failed")]
    Listing(#[from] S3ListingError),
    #[error("could not retrieve the file content")]
    Content(#[from] FileContentError),
    #[error("invalid S3 signed header")]
    Header,
    #[error("S3 page limit exceeded")]
    PageLimit,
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
            Self::Metadata => match retrieve_file()? {},
            Self::Files(mut request, action) => {
                return files::execute(&mut request, action, source, client)
                    .boxed()
                    .await;
            }
            Self::Upload(request, context, created) => {
                return upload(request, context, created, source, client).await;
            }
            Self::Create(input, original, clock) => {
                return create(input, *original, clock, source, client).await;
            }
            Self::Retrieve(input, now) => {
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
                let reply = transfer(client, request).await?;
                decode_batch_status(&reply.body, reply.status, now)?
            }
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

async fn create<Source, Client>(
    input: CreateBatchInput<'_>,
    original: OriginalBatchRequest,
    clock: &(dyn Fn() -> i64 + Sync),
    source: &Source,
    client: &Client,
) -> Result<Output, NativeError>
where
    Source: CredentialSource,
    Client: ControlPlaneTransport,
{
    let signed = transform_create_batch_request(input, |settings, region| {
        source.resolve(settings.clone(), region.to_owned())
    })
    .await?;
    let request = ControlPlaneRequest {
        method: signed.method,
        url: signed.url,
        headers: signed.headers.into_iter().collect(),
        body: signed.data.into_bytes(),
    };
    let raw = transfer(client, request).await?;
    let batch = create_batch_reply(&raw.body, original, clock)?;
    Ok(Output::Created(Box::new(batch)))
}

async fn transfer<Client>(
    client: &Client,
    request: ControlPlaneRequest,
) -> Result<ControlPlaneReply, NativeError>
where
    Client: ControlPlaneTransport,
{
    let reply = client.send(request).await?;
    if !(200..300).contains(&reply.status) {
        return Err(NativeError::Rejected(reply));
    }
    Ok(reply)
}

async fn upload<Lookup, Source, Client>(
    mut request: CreateFileRequest<'_>,
    context: BatchRecordContext<'_, Lookup>,
    created: i64,
    source: &Source,
    client: &Client,
) -> Result<Output, NativeError>
where
    Lookup: ModelInfoLookup,
    Source: CredentialSource,
    Client: ControlPlaneTransport,
{
    let put = transform_create_file_request(&mut request, &context, |settings, region| {
        source.resolve(settings.clone(), region.to_owned())
    })
    .boxed()
    .await?;
    let reply = transfer(
        client,
        ControlPlaneRequest {
            method: put.method,
            url: put.url,
            headers: put.headers,
            body: put.data.into_bytes(),
        },
    )
    .await?;
    let file = transform_create_file_response(request.litellm_params, &reply.headers, created)?;
    Ok(Output::Uploaded(Box::new(file)))
}
