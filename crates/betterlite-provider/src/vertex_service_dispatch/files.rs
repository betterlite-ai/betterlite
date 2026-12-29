use super::{Services, VertexServicePrepared, VertexServiceResult, native::NativeError};
use crate::operation::success;
use crate::vertex_dispatch::runtime::CatalogLookup;
use betterlite_bedrock::s3_access::{TrustedModelCredentials, TrustedValue, frozen_mapping};
use betterlite_config::{types::Config, vertex::GeminiThinkingSettings};
use betterlite_core::api::model_credentials::trusted_snapshot;
use betterlite_core::api::vertex_service_bindings::{
    BatchProjection, ProjectionError, SLOT, deployment_fields, normalize_roles,
};
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_models::controls::call_params::TrustedCredentials;
use betterlite_prompts::arguments::json::{Json, Object};
use betterlite_prompts::media::inline::RemoteMediaFetcher;
use betterlite_vertex::cache_lookup::transport::CacheTransport;
use betterlite_vertex::gemini_media::gcs_metadata::GcsDeps;
use betterlite_vertex::gemini_thinking::settings::{
    MinimalEffortSupport, ThinkingBudgets, ThinkingSettings,
};
use betterlite_vertex::google_count_tokens::transport::header_map;
use betterlite_vertex::vertex_batch_upload::rows::{RowContext, RowMappers};
use betterlite_vertex::vertex_batch_upload::upload::{error::UploadError, vertex_batch_upload};
use betterlite_vertex::vertex_files::{
    FileRequest,
    auth::{EnvironmentRequest, validate_environment},
    error::VertexFilesError,
    records::{MetadataShape, decode_vertex_file_metadata, deleted_file},
    selection::{BatchJsonlFiles, SelectedUpload, select_upload},
    targets::{ReadTarget, read_url, upload_url},
};
use betterlite_vertex::vertex_gcs_access::bucket::{self, BucketCandidates};
use betterlite_vertex::vertex_interactions::mint::MintAccessToken;
use futures_util::StreamExt as _;
use http::{HeaderMap, HeaderValue, Method};
use secrecy::{ExposeSecret as _, SecretString};
use std::{collections::BTreeMap, pin::pin, ptr, time::Duration};
use thiserror::Error;
use uuid::Uuid;
#[derive(Clone, Default)]
pub struct Storage {
    pub buckets: BucketCandidates,
    pub trusted: TrustedModelCredentials,
    pub account: Option<SecretString>,
    pub api_key: Option<SecretString>,
    pub headers: BTreeMap<String, String>,
    pub extra_headers: Option<SecretString>,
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
        let &GcsDeps { transport, tokens } = self.gcs.as_ref()?;
        Some(GcsDeps { transport, tokens })
    }
}
pub enum FileOperation<'call> {
    Upload(PreparedUpload<'call>),
    Metadata(&'call str),
    Delete(&'call str),
}
pub struct PreparedUpload<'call>(&'call VertexServicePrepared, String, RequestBody);
#[derive(Debug, Error)]
#[error(transparent)]
pub enum PreparationError {
    File(#[from] VertexFilesError),
    Row(#[from] UploadError<ProjectionError>),
    #[error("the translated file exceeds the configured request limit of {0} bytes")]
    TooLarge(usize),
}
pub async fn prepare_upload<'call, Fetch>(
    mut request: FileRequest<'_>,
    deployment: &'call VertexServicePrepared,
    id: Uuid,
    context: &RowContext<'_, BatchRows<'_>, Fetch>,
) -> Result<FileOperation<'call>, PreparationError>
where
    Fetch: RemoteMediaFetcher + Sync,
{
    request.custom_endpoint = deployment.custom_endpoint;
    let base = deployment.api_base.as_deref();
    let url = upload_url(&request, base, &deployment.storage.buckets, id)?;
    let chosen = select_upload(&request, &BatchJsonlFiles)?;
    let mime = chosen.content_type().unwrap_or("application/octet-stream");
    let content_type = HeaderValue::from_static(mime);
    let data = match chosen {
        SelectedUpload::Bytes(data) => data,
        SelectedUpload::Converted(file) | SelectedUpload::Passthrough(file) => {
            let limits = context.mappers.projection.limits;
            let (purpose, flag) = (request.purpose.wire_name(), Json::Bool(request.passthrough));
            let source = vertex_batch_upload(file, purpose, &flag, context, limits.max_event_bytes);
            let mut chunks = pin!(source);
            let mut bytes = Vec::new();
            while let Some(chunk) = chunks.next().await {
                let row = chunk?;
                if bytes.len().saturating_add(row.len()) > limits.max_json_bytes {
                    return Err(PreparationError::TooLarge(limits.max_json_bytes));
                }
                bytes.extend(row);
            }
            bytes
        }
    };
    let body = RequestBody::Bytes { content_type, data };
    Ok(FileOperation::Upload(PreparedUpload(deployment, url, body)))
}
type FileTarget = (Method, String, RequestBody);
impl FileOperation<'_> {
    fn target(self, deployment: &VertexServicePrepared) -> Result<FileTarget, NativeError> {
        let storage = &deployment.storage;
        let metadata = |id| read_url(id, &storage.buckets, &storage.trusted, ReadTarget::Metadata);
        match self {
            Self::Upload(PreparedUpload(owner, url, body)) if ptr::addr_eq(owner, deployment) => {
                Ok((Method::POST, url, body))
            }
            Self::Upload(_) => Err(NativeError::WrongUpload),
            Self::Metadata(id) => Ok((Method::GET, metadata(id)?, RequestBody::Empty)),
            Self::Delete(id) => Ok((Method::DELETE, metadata(id)?, RequestBody::Empty)),
        }
    }
}
pub async fn run_file<Transport, Fetch>(
    deployment: &VertexServicePrepared,
    operation: FileOperation<'_>,
    deadline: Duration,
    services: &Services<'_, Transport, Fetch>,
) -> Result<VertexServiceResult, NativeError>
where
    Transport: CacheTransport,
    Fetch: Sync,
{
    let (method, url, body) = operation.target(deployment)?;
    let storage = &deployment.storage;
    let api_key = storage.api_key.as_ref();
    let headers = file_headers(deployment, &storage.headers, api_key, services.credentials).await?;
    let outbound = OutboundRequest {
        method: method.clone(),
        url: url.parse()?,
        query: Vec::new(),
        headers,
        body,
        deadline,
    };
    let response = success(services.transport.send(outbound).await?)?;
    let shape = match method {
        Method::DELETE => return Ok(VertexServiceResult::Deleted(deleted_file(Some(&url)))),
        Method::POST => MetadataShape::Upload,
        _ => MetadataShape::Retrieve,
    };
    let file = decode_vertex_file_metadata(&response.body, shape, services.local)?;
    Ok(VertexServiceResult::File(Box::new(file)))
}
pub async fn file_headers(
    entry: &VertexServicePrepared,
    fallback: &BTreeMap<String, String>,
    api_key: Option<&SecretString>,
    tokens: &dyn MintAccessToken,
) -> Result<HeaderMap, NativeError> {
    let headers = match &entry.storage.extra_headers {
        Some(secret) => serde_json::from_str(secret.expose_secret())
            .map_err(|error| NativeError::Setting("extra_headers", Some(error.classify())))?,
        None => fallback.clone(),
    };
    let request = EnvironmentRequest {
        headers,
        api_key,
        credentials: entry.credentials.as_deref(),
        project: entry.project.as_deref(),
    };
    Ok(header_map(&validate_environment(request, tokens).await?)?)
}
pub fn file_deployment(
    config: &Config,
    environment: &BTreeMap<String, String>,
    credentials: Option<&TrustedCredentials>,
    base: Option<String>,
) -> Result<VertexServicePrepared, NativeError> {
    let mut fields = credentials.cloned().unwrap_or_default().values;
    if let Some(slot) = fields.get(SLOT)
        && let Ok(index) = slot.expose_secret().parse()
        && let Some(pins) = deployment_fields(config, index)
    {
        fields.extend(trusted_snapshot(&pins).values);
    }
    let field = |key: &str| Some(fields.get(key)?.expose_secret().to_owned());
    let settings = &config.sections.vertex_credential_sources;
    let mut deployment = VertexServicePrepared::configured(settings, base, &|key| Ok(field(key)))?;
    let legacy = "allow_legacy_cloud_file_ids";
    let account =
        field("vertex_credentials").or_else(|| environment.get("VERTEXAI_CREDENTIALS").cloned());
    deployment.storage.account = account.map(SecretString::from);
    deployment.storage.buckets = BucketCandidates {
        deployment: field("gcs_bucket_name"),
        deployment_alias: field("bucket_name"),
        batch_environment: environment.get(bucket::GCS_BATCH_BUCKET_ENV).cloned(),
        environment: environment.get(bucket::GCS_BUCKET_ENV).cloned(),
    };
    let flag = field(legacy).map(|value| (legacy.to_owned(), TrustedValue::Text(value)));
    deployment.storage.trusted = frozen_mapping(flag);
    deployment.storage.extra_headers = fields.remove("extra_headers");
    Ok(deployment)
}
impl MinimalEffortSupport for CatalogLookup {
    fn disables_minimal(&self, model: &str) -> bool {
        let key = self.catalog.lookup.get(model);
        let entry = key.and_then(|name| self.catalog.entries.get(name.as_ref()));
        let reasoning = entry.map(|data| &data.fields.capabilities.reasoning);
        reasoning.and_then(|settings| settings.supports_min_reasoning_effort) == Some(false)
    }
}
#[must_use]
pub const fn thinking(settings: GeminiThinkingSettings) -> ThinkingSettings {
    let [minimum, flash, pro, lite, low, medium, high, disable] = settings.budgets;
    ThinkingSettings {
        budgets: ThinkingBudgets {
            minimal: minimum,
            minimal_flash: flash,
            minimal_pro: pro,
            minimal_flash_lite: lite,
            low,
            medium,
            high,
            disable,
        },
        default_thinking_level_low: settings.default_thinking_level_low,
    }
}
