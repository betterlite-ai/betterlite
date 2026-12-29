use super::VertexServicePrepared;
use super::files::{Storage, file_deployment};
use super::native::NativeError;
use crate::api::file_provider_selection::FileProviderConfig;
use betterlite_config::types::Config;
use betterlite_core::api::batch_provider_cancel::http::sdk_timeout;
use betterlite_core::api::file_content_stream::target::{
    ContentOperation, ContentReply, ContentTarget, FileContentDispatch, GenericContent, NewLogger,
};
use betterlite_http::error::HttpError;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_logging::gcs_client::gcs_storage_auth::{
    GcsBucketBase, error::GcsClientError, initialization_behaviors::initialize,
};
use betterlite_logging::gcs_logger::{
    auth::GoogleCloudAuth,
    transport::{GcsTransportError, PooledGcsClient},
};
use betterlite_logging::gcs_mock::auth::VertexAuth;
use betterlite_logging::gcs_mock::client::{GcsHttpClient, GcsMockClient, GcsMockError};
use betterlite_logging::gcs_mock::request::{GcsReadRequest, GcsRequest};
use betterlite_models::decisions::Json;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::batches::sdk::{Timeout, TimeoutError};
use betterlite_openai::files::error::{FilesError, StatusError};
use betterlite_openai::files::records::FileContentRequest;
use betterlite_openai::files::stream::{FileContentStreamingResult, read_error_body};
use betterlite_vertex::google_count_tokens::{error::GoogleCountError, transport::header_map};
use betterlite_vertex::vertex_batch_download::records::ConversionContext;
use betterlite_vertex::vertex_batch_download::streaming::FileContentStreamingResult as Source;
use betterlite_vertex::vertex_batch_download::streaming::transform_file_content_stream;
use betterlite_vertex::vertex_file_content::execution::error::FileContentError;
use betterlite_vertex::vertex_file_content::execution::{ContentRead, file_content};
use betterlite_vertex::vertex_file_content::settings::ReadDeployment;
use betterlite_vertex::vertex_files::auth::{EnvironmentRequest, validate_environment};
use betterlite_vertex::vertex_files::error::VertexFilesError;
use betterlite_vertex::vertex_files::targets::{ReadTarget, read_url};
use betterlite_vertex::vertex_interactions::mint::MintAccessToken;
use futures_util::stream::once;
use http::{HeaderMap, Method};
use secrecy::ExposeSecret as _;
use std::{collections::BTreeMap, future::ready, num::NonZeroUsize, sync::Arc};
use thiserror::Error;
use uuid::Uuid;

#[derive(Debug, Error)]
#[error(transparent)]
pub enum DownloadError {
    Deployment(#[from] NativeError),
    Target(#[from] VertexFilesError),
    Authentication(#[from] GcsClientError<GoogleCloudAuth, PooledGcsClient>),
    Headers(#[from] GoogleCountError),
    Mock(#[from] GcsMockError<GcsTransportError>),
    Deadline(#[from] TimeoutError),
    Buffered(#[from] FileContentError<GoogleCloudAuth, PooledGcsClient>),
    Files(#[from] FilesError),
}

pub struct Download<'server> {
    pub config: &'server Config,
    pub environment: &'server BTreeMap<String, String>,
    pub client: &'server ProxiedClient,
    pub credentials: &'server dyn MintAccessToken,
    pub buffered_auth: &'server GoogleCloudAuth,
    pub now: i64,
    pub next_id: fn() -> Uuid,
}

pub struct VertexContent<'server, Base> {
    pub fallback: Base,
    pub download: Download<'server>,
}

impl<Base> FileContentDispatch for VertexContent<'_, Base>
where
    Base: FileContentDispatch<Config = FileProviderConfig, Client = ()>,
    Base::Error: From<DownloadError>,
{
    type Config = FileProviderConfig;
    type Client = ();
    type Logging = Base::Logging;
    type Error = Base::Error;

    fn files_config(&self, provider: ProviderId) -> Option<Self::Config> {
        self.fallback.files_config(provider)
    }

    fn create_logging(&self, seed: &NewLogger) -> Arc<Self::Logging> {
        self.fallback.create_logging(seed)
    }

    async fn content(
        &self,
        target: ContentTarget<'_, Self::Config, ()>,
        operation: ContentOperation<'_>,
    ) -> Result<ContentReply, Self::Error> {
        if let ContentTarget::Generic(content) = &target
            && content.config == FileProviderConfig::VertexAi
        {
            return Ok(self.download.read(content, operation).await?);
        }
        self.fallback.content(target, operation).await
    }
}

impl Download<'_> {
    pub async fn read(
        &self,
        content: &GenericContent<'_, FileProviderConfig, ()>,
        operation: ContentOperation<'_>,
    ) -> Result<ContentReply, DownloadError> {
        let entry = file_deployment(self.config, self.environment, content.trusted, None)?;
        let storage = &entry.storage;
        let http = PooledGcsClient {
            client: self.client.clone(),
        };
        let environment = Arc::new(self.environment.clone());
        let base = initialize(environment, None, self.buffered_auth.clone(), http)?;
        let mut conversion = ConversionContext {
            now: self.now,
            ids: Box::new(self.next_id),
        };
        let settings = &self.config.sections.batch_cost_finalize;
        let disabled = settings.disable_output_transformation;
        let (request, chunk_size) = match operation {
            ContentOperation::Streamed {
                request,
                chunk_size,
            } => (request, chunk_size),
            ContentOperation::Buffered { request } => {
                return Ok(buffered(&base, request, storage, disabled, &mut conversion).await?);
            }
        };
        let id = &request.file_id;
        let url = read_url(id, &storage.buckets, &storage.trusted, ReadTarget::Content)?;
        let mock = base.is_mock_mode.then_some(&base.client);
        let headers = if base.is_mock_mode {
            HeaderMap::new()
        } else {
            self.stream_headers(&entry, content).await?
        };
        let timeout = sdk_timeout(&content.mode.timeout);
        let stream = open(self.client, &url, headers, timeout, mock).await?;
        Ok(streamed(stream, &url, disabled, conversion, chunk_size)
            .await
            .map_err(|source| FilesError::Body { source })?)
    }

    async fn stream_headers(
        &self,
        entry: &VertexServicePrepared,
        content: &GenericContent<'_, FileProviderConfig, ()>,
    ) -> Result<HeaderMap, DownloadError> {
        let auth = EnvironmentRequest {
            headers: content.headers.clone(),
            api_key: content.params.api_key.as_ref(),
            credentials: entry.credentials.as_deref(),
            project: entry.project.as_deref(),
        };
        Ok(header_map(
            &validate_environment(auth, self.credentials).await?,
        )?)
    }
}

async fn open(
    client: &ProxiedClient,
    url: &str,
    headers: HeaderMap,
    timeout: Timeout,
    mock: Option<&GcsMockClient<PooledGcsClient>>,
) -> Result<Source, DownloadError> {
    if let Some(mocked) = mock {
        let read = GcsReadRequest {
            url: url.to_owned(),
            headers,
            params: BTreeMap::new(),
            follow_redirects: None,
        };
        let reply = mocked.send(GcsRequest::Get(read)).await?;
        return Ok(Source {
            headers: reply.headers,
            stream: Box::pin(once(ready(Ok(reply.body)))),
        });
    }
    let invalid = |source| FilesError::BaseUrl { source };
    let outbound = OutboundRequest {
        method: Method::GET,
        url: url.parse().map_err(invalid)?,
        query: Vec::new(),
        body: RequestBody::Empty,
        headers,
        deadline: timeout.duration()?,
    };
    let failed = |source| FilesError::Transport { source };
    let answer = client.send(outbound).await.map_err(failed)?;
    let status = answer.response.status();
    if !status.is_success() {
        let body = read_error_body(answer.body_stream()).await;
        let error = StatusError::from_response(status.as_u16(), &body);
        return Err(DownloadError::Files(FilesError::Status(Box::new(error))));
    }
    Ok(Source {
        headers: answer.response.headers().clone(),
        stream: answer.body_stream(),
    })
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

pub async fn buffered<Auth, Http>(
    base: &GcsBucketBase<Auth, Http>,
    request: &FileContentRequest,
    storage: &Storage,
    disabled: bool,
    state: &mut ConversionContext,
) -> Result<ContentReply, FileContentError<Auth, Http>>
where
    Auth: VertexAuth + Clone,
    Http: GcsHttpClient,
{
    let account = storage.account.as_ref();
    let deployment = ReadDeployment {
        gcs_bucket_name: storage.buckets.deployment.clone().map(Json::Text),
        bucket_name: storage.buckets.deployment_alias.clone().map(Json::Text),
        vertex_credentials: account.map(|key| Json::Text(key.expose_secret().to_owned())),
    };
    let read = ContentRead {
        request,
        deployment: &deployment,
        trusted: &storage.trusted,
        credentials: None,
        disabled,
    };
    let result = file_content(base, &read, state).await?;
    Ok(ContentReply::Buffered(Box::new(result)))
}
mod tests;
