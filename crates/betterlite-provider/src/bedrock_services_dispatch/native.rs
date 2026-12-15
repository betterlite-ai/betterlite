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

pub enum FileAction<'a> {
    Content(&'a str),
    Delete(&'a str),
    List {
        purpose: Option<&'a str>,
        max_pages: NonZeroUsize,
    },
}

// Async invocations use the embedding runtime and its own client factory.
pub struct AsyncJob<'a>(BoxFuture<'a, Result<Output, NativeError>>);

impl<'a> AsyncJob<'a> {
    #[must_use]
    pub fn status<Source, Factory>(
        call: AsyncStatusCall<'a>,
        services: &'a StatusServices<'a, Source, Factory>,
        logger: Option<&'a mut StatusLogger<'a>>,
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

pub enum Native<'a, Lookup> {
    Upload(CreateFileRequest<'a>, BatchRecordContext<'a, Lookup>, i64),
    Metadata,
    Files(S3FilesRequest<'a>, FileAction<'a>),
    Create(
        CreateBatchInput<'a>,
        Box<OriginalBatchRequest>,
        &'a (dyn Fn() -> i64 + Sync),
    ),
    Retrieve(RetrieveRequest<'a>, i64),
    AsyncStatus(AsyncJob<'a>),
    Status(JobStatusCall<'a>, Option<&'a mut CallLogger<'a>>),
    Cancel(CancelBatchCall<'a>, Option<&'a mut CallLogger<'a>>),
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
        match self {
            Self::Metadata => match retrieve_file()? {},
            Self::Files(request, action) => {
                files::execute(request, action, source, client)
                    .boxed()
                    .await
            }
            Self::Upload(request, context, created) => {
                upload(request, context, created, source, client).await
            }
            Self::Create(input, original, clock) => {
                create(input, *original, clock, source, client).await
            }
            Self::Retrieve(input, now) => retrieve(input, now, source, client).await,
            Self::AsyncStatus(job) => job.0.await,
            Self::Status(call, logger) => {
                let batch = retrieve_model_job_status(call, source, client, logger).await?;
                Ok(Output::Batch(Box::new(batch)))
            }
            Self::Cancel(call, logger) => {
                let batch = cancel_batch(call, source, client, logger).await?;
                Ok(Output::Batch(Box::new(batch)))
            }
            Self::ListBatches => Err(NativeError::ListUnsupported { status: 400 }),
        }
    }
}

async fn create<Source: CredentialSource, Client: ControlPlaneTransport>(
    input: CreateBatchInput<'_>,
    original: OriginalBatchRequest,
    clock: &(dyn Fn() -> i64 + Sync),
    source: &Source,
    client: &Client,
) -> Result<Output, NativeError> {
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

async fn transfer<Client: ControlPlaneTransport>(
    client: &Client,
    request: ControlPlaneRequest,
) -> Result<ControlPlaneReply, NativeError> {
    let reply = client.send(request).await?;
    if !(200..300).contains(&reply.status) {
        return Err(NativeError::Rejected(reply));
    }
    Ok(reply)
}

async fn upload<
    Lookup: ModelInfoLookup,
    Source: CredentialSource,
    Client: ControlPlaneTransport,
>(
    mut request: CreateFileRequest<'_>,
    context: BatchRecordContext<'_, Lookup>,
    created: i64,
    source: &Source,
    client: &Client,
) -> Result<Output, NativeError> {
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
async fn retrieve<Source: CredentialSource, Client: ControlPlaneTransport>(
    input: RetrieveRequest<'_>,
    now: i64,
    source: &Source,
    client: &Client,
) -> Result<Output, NativeError> {
    let get = retrieve_signed_request(input, |settings, region| {
        source.resolve(settings.clone(), region.to_owned())
    })
    .await?;
    let reply = transfer(
        client,
        ControlPlaneRequest {
            method: get.method,
            url: get.url,
            headers: get.headers,
            body: get.body,
        },
    )
    .await?;
    let batch = decode_batch_status(&reply.body, reply.status, now)?;
    Ok(Output::Batch(Box::new(batch)))
}
