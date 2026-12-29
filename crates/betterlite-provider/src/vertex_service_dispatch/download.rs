use super::files::{Storage, file_deployment};
use crate::api::file_provider_selection::FileProviderConfig;
use betterlite_config::types::Config;
use betterlite_core::api::batch_provider_cancel::http::sdk_timeout;
use betterlite_core::api::file_content_stream::target::{
    ContentOperation, ContentReply, GenericContent,
};
use betterlite_http::error::HttpError;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_logging::gcs_client::gcs_storage_auth::{
    GcsBucketBase, header_construction_behaviors::construct_request_headers,
    initialization_behaviors::initialize,
};
use betterlite_logging::gcs_logger::{auth::GoogleCloudAuth, transport::PooledGcsClient};
use betterlite_logging::gcs_mock::auth::VertexAuth;
use betterlite_logging::gcs_mock::client::{GcsHttpClient, GcsMockClient};
use betterlite_logging::gcs_mock::request::{GcsReadRequest, GcsRequest};
use betterlite_models::decisions::Json;
use betterlite_openai::batches::sdk::Timeout;
use betterlite_openai::files::error::{FilesError, StatusError};
use betterlite_openai::files::records::FileContentRequest;
use betterlite_openai::files::stream::{FileContentStreamingResult, read_error_body};
use betterlite_vertex::google_count_tokens::transport::header_map;
use betterlite_vertex::vertex_batch_download::records::ConversionContext;
use betterlite_vertex::vertex_batch_download::streaming::FileContentStreamingResult as Source;
use betterlite_vertex::vertex_batch_download::streaming::transform_file_content_stream;
use betterlite_vertex::vertex_file_content::execution::{ContentRead, file_content};
use betterlite_vertex::vertex_file_content::settings::ReadDeployment;
use betterlite_vertex::vertex_files::targets::{ReadTarget, read_url};
use betterlite_vertex::vertex_gcs_access::bucket::configured_bucket_name;
use futures_util::stream::once;
use http::{HeaderMap, Method};
use jiff::Timestamp;
use secrecy::ExposeSecret as _;
use std::{collections::BTreeMap, fmt::Display, future::ready, num::NonZeroUsize, sync::Arc};
use uuid::Uuid;

fn failure<E>(error: E) -> FilesError
where
    E: Display,
{
    let status = StatusError::from_response(500, error.to_string().as_bytes());
    FilesError::Status(Box::new(status))
}

pub async fn download(
    config: &Config,
    env: &BTreeMap<String, String>,
    client: &ProxiedClient,
    content: &GenericContent<'_, FileProviderConfig, ()>,
    operation: ContentOperation<'_>,
) -> Result<ContentReply, FilesError> {
    let entry = file_deployment(config, env, content.trusted, None);
    let storage = entry.map_err(failure)?.storage;
    let bucket = configured_bucket_name(&storage.buckets).map_err(failure)?;
    let http = PooledGcsClient {
        client: client.clone(),
    };
    let auth = GoogleCloudAuth::default();
    let base = initialize(Arc::new(env.clone()), None, auth, http).map_err(failure)?;
    let mut conversion = ConversionContext {
        now: Timestamp::now().as_second(),
        ids: Box::new(Uuid::new_v4),
    };
    let settings = &config.sections.batch_cost_finalize;
    let disabled = settings.disable_output_transformation;
    let (id, chunk_size) = match operation {
        ContentOperation::Streamed {
            request,
            chunk_size,
        } => (&request.file_id, chunk_size),
        ContentOperation::Buffered { request } => {
            return buffered(&base, request, &storage, disabled, &mut conversion).await;
        }
    };
    let fallback = base.path_service_account.as_ref();
    let account = storage.account.as_ref().or(fallback);
    let url =
        read_url(id, &storage.buckets, &storage.trusted, ReadTarget::Content).map_err(failure)?;
    let fields = construct_request_headers(&base, &bucket, account, None).await;
    let timeout = sdk_timeout(&content.mode.timeout);
    let headers = header_map(&fields.map_err(failure)?).map_err(failure)?;
    let mock = base.is_mock_mode.then_some(&base.client);
    let stream = open(client, &url, headers, timeout, mock).await?;
    let reply = streamed(stream, &url, disabled, conversion, chunk_size).await;
    reply.map_err(|source| FilesError::Body { source })
}

async fn open(
    client: &ProxiedClient,
    url: &str,
    headers: HeaderMap,
    timeout: Timeout,
    mock: Option<&GcsMockClient<PooledGcsClient>>,
) -> Result<Source, FilesError> {
    if let Some(mocked) = mock {
        let read = GcsReadRequest {
            url: url.to_owned(),
            headers,
            params: BTreeMap::new(),
            follow_redirects: None,
        };
        let reply = mocked.send(GcsRequest::Get(read)).await.map_err(failure)?;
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
        deadline: timeout.duration().map_err(failure)?,
    };
    let failed = |source| FilesError::Transport { source };
    let answer = client.send(outbound).await.map_err(failed)?;
    let status = answer.response.status();
    if !status.is_success() {
        let body = read_error_body(answer.body_stream()).await;
        let error = StatusError::from_response(status.as_u16(), &body);
        return Err(FilesError::Status(Box::new(error)));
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
) -> Result<ContentReply, FilesError>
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
    let result = file_content(base, &read, state).await.map_err(failure)?;
    Ok(ContentReply::Buffered(Box::new(result)))
}
mod tests;
