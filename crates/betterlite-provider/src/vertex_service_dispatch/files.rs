use std::collections::BTreeMap;
use std::num::NonZeroUsize;
use std::pin::pin;
use std::time::Duration;

use betterlite_bedrock::s3_access::TrustedModelCredentials;
use betterlite_core::api::file_content_stream::target::ContentReply;
use betterlite_core::api::vertex_service_bindings::{
    BatchProjection, ProjectionError, normalize_roles,
};
use betterlite_http::error::HttpError;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_logging::gcs_client::gcs_storage_auth::GcsBucketBase;
use betterlite_logging::gcs_mock::auth::VertexAuth;
use betterlite_logging::gcs_mock::client::GcsHttpClient;
use betterlite_openai::files::stream::FileContentStreamingResult;
use betterlite_prompts::arguments::json::{Json, Object};
use betterlite_prompts::media::inline::RemoteMediaFetcher;
use betterlite_vertex::cache_lookup::transport::CacheTransport;
use betterlite_vertex::gemini_media::gcs_metadata::GcsDeps;
use betterlite_vertex::google_count_tokens::transport::header_map;
use betterlite_vertex::vertex_batch_download::records::ConversionContext;
use betterlite_vertex::vertex_batch_download::streaming::{
    FileContentStreamingResult as Source, transform_file_content_stream,
};
use betterlite_vertex::vertex_batch_upload::rows::{RowContext, RowMappers};
use betterlite_vertex::vertex_batch_upload::upload::error::UploadError;
use betterlite_vertex::vertex_batch_upload::upload::vertex_batch_upload;
use betterlite_vertex::vertex_file_content::execution::error::FileContentError;
use betterlite_vertex::vertex_file_content::execution::{ContentRead, file_content};
use betterlite_vertex::vertex_files::FileRequest;
use betterlite_vertex::vertex_files::auth::{EnvironmentRequest, validate_environment};
use betterlite_vertex::vertex_files::error::VertexFilesError;
use betterlite_vertex::vertex_files::records::{
    MetadataShape, decode_vertex_file_metadata, deleted_file,
};
use betterlite_vertex::vertex_files::selection::{BatchJsonlFiles, SelectedUpload, select_upload};
use betterlite_vertex::vertex_files::targets::{ReadTarget, read_url, upload_url};
use betterlite_vertex::vertex_gcs_access::bucket::BucketCandidates;
use futures_util::StreamExt as _;
use http::{HeaderValue, Method};
use thiserror::Error;
use uuid::Uuid;

use super::native::NativeError;
use super::{Services, VertexServicePrepared, VertexServiceResult};
use crate::operation::success;

#[derive(Clone, Default)]
pub struct Storage {
    pub buckets: BucketCandidates,
    pub trusted: TrustedModelCredentials,
}

pub struct BatchRows<'call> {
    pub projection: BatchProjection<'call>,
    pub gcs: Option<GcsDeps<'call>>,
}

impl RowMappers for BatchRows<'_> {
    type Error = ProjectionError;

    fn responses_to_chat(&self, provider: &str, body: &Object) -> Result<Object, Self::Error> {
        self.projection.chat_body(provider, body)
    }
    fn developer_to_system(&self, messages: Vec<Object>) -> Result<Vec<Object>, Self::Error> {
        normalize_roles(&messages)
    }
    fn gcs_deps(&self) -> Option<GcsDeps<'_>> {
        self.gcs.as_ref().map(|deps| GcsDeps {
            transport: deps.transport,
            tokens: deps.tokens,
        })
    }
}

pub struct Upload<'file> {
    request: FileRequest<'file>,
    id: Uuid,
    body: RequestBody,
}

pub enum FileOperation<'call> {
    Upload(Upload<'call>),
    Metadata(&'call str),
    Delete(&'call str),
}

#[derive(Debug, Error)]
pub enum PreparationError {
    #[error(transparent)]
    File(#[from] VertexFilesError),
    #[error(transparent)]
    Row(#[from] UploadError<ProjectionError>),
    #[error("the translated file exceeds the configured request limit of {limit} bytes")]
    TooLarge { limit: usize },
}

pub async fn prepare_upload<'file, Fetch: RemoteMediaFetcher + Sync>(
    request: FileRequest<'file>,
    id: Uuid,
    context: &RowContext<'_, BatchRows<'_>, Fetch>,
) -> Result<FileOperation<'file>, PreparationError> {
    let selection = select_upload(&request, &BatchJsonlFiles)?;
    let content_type = HeaderValue::from_static(
        selection
            .content_type()
            .unwrap_or("application/octet-stream"),
    );
    let data = match selection {
        SelectedUpload::Bytes(data) => data,
        SelectedUpload::Converted(file) | SelectedUpload::Passthrough(file) => {
            let limits = context.mappers.projection.limits;
            let source = vertex_batch_upload(
                file,
                request.purpose.wire_name(),
                &Json::Bool(request.passthrough),
                context,
                limits.max_event_bytes,
            );
            let mut chunks = pin!(source);
            let mut bytes = Vec::new();
            while let Some(chunk) = chunks.next().await {
                let row = chunk?;
                if bytes.len().saturating_add(row.len()) > limits.max_json_bytes {
                    return Err(PreparationError::TooLarge {
                        limit: limits.max_json_bytes,
                    });
                }
                bytes.extend(row);
            }
            bytes
        }
    };
    Ok(FileOperation::Upload(Upload {
        request,
        id,
        body: RequestBody::Bytes { content_type, data },
    }))
}

impl FileOperation<'_> {
    fn target(
        self,
        deployment: &VertexServicePrepared,
    ) -> Result<(Method, String, RequestBody), VertexFilesError> {
        let storage = &deployment.storage;
        match self {
            Self::Upload(mut upload) => {
                upload.request.custom_endpoint = deployment.custom_endpoint;
                let url = upload_url(
                    &upload.request,
                    deployment.api_base.as_deref(),
                    &storage.buckets,
                    upload.id,
                )?;
                Ok((Method::POST, url, upload.body))
            }
            Self::Metadata(id) | Self::Delete(id) => {
                let url = read_url(id, &storage.buckets, &storage.trusted, ReadTarget::Metadata)?;
                let method = if matches!(self, Self::Delete(_)) {
                    Method::DELETE
                } else {
                    Method::GET
                };
                Ok((method, url, RequestBody::Empty))
            }
        }
    }
}

pub(super) async fn run_file<Transport: CacheTransport, Fetch>(
    deployment: &VertexServicePrepared,
    operation: FileOperation<'_>,
    deadline: Duration,
    services: &Services<'_, Transport, Fetch>,
) -> Result<VertexServiceResult, NativeError> {
    let (method, url, body) = operation.target(deployment)?;
    let request = EnvironmentRequest {
        headers: BTreeMap::new(),
        api_key: None,
        credentials: deployment.credentials.as_deref(),
        project: deployment.project.as_deref(),
    };
    let auth = validate_environment(request, services.credentials).await?;
    let outbound = OutboundRequest {
        method: method.clone(),
        url: url.parse()?,
        query: Vec::new(),
        headers: header_map(&auth)?,
        body,
        deadline,
    };
    let response = success(services.transport.send(outbound).await?)?;
    if method == Method::DELETE {
        return Ok(VertexServiceResult::Deleted(deleted_file(Some(&url))));
    }
    let shape = if method == Method::POST {
        MetadataShape::Upload
    } else {
        MetadataShape::Retrieve
    };
    let file = decode_vertex_file_metadata(&response.body, shape, services.local)?;
    Ok(VertexServiceResult::File(Box::new(file)))
}

pub async fn streamed(
    source: Source,
    url: &str,
    disabled: bool,
    context: ConversionContext,
    chunk_size: Option<NonZeroUsize>,
) -> Result<ContentReply, HttpError> {
    let converted =
        transform_file_content_stream(source.stream, url, source.headers, disabled, context)
            .await?;
    let output = FileContentStreamingResult::new(converted.stream, &converted.headers, chunk_size);
    Ok(ContentReply::Streamed(Box::new(output)))
}

pub async fn buffered<Auth: VertexAuth + Clone, Http: GcsHttpClient>(
    base: &GcsBucketBase<Auth, Http>,
    read: &ContentRead<'_>,
    state: &mut ConversionContext,
) -> Result<ContentReply, FileContentError<Auth, Http>> {
    let result = file_content(base, read, state).await?;
    Ok(ContentReply::Buffered(Box::new(result)))
}
