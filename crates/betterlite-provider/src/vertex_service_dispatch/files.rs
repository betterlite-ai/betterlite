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
use betterlite_vertex::vertex_gcs_access::bucket::{
    BucketCandidates, GCS_BATCH_BUCKET_ENV, GCS_BUCKET_ENV,
};
use futures_util::StreamExt as _;
use http::{HeaderValue, Method};
use secrecy::{ExposeSecret as _, SecretString};
use std::{collections::BTreeMap, pin::pin, time::Duration};
use thiserror::Error;
use uuid::Uuid;
#[derive(Clone, Default)]
pub struct Storage {
    pub buckets: BucketCandidates,
    pub trusted: TrustedModelCredentials,
    pub account: Option<SecretString>,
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
pub enum FileOperation<'call> {
    Upload(FileRequest<'call>, Uuid, RequestBody),
    Metadata(&'call str),
    Delete(&'call str),
}
#[derive(Debug, Error)]
#[error(transparent)]
pub enum PreparationError {
    File(#[from] VertexFilesError),
    Row(#[from] UploadError<ProjectionError>),
    #[error("the translated file exceeds the configured request limit of {0} bytes")]
    TooLarge(usize),
}

pub async fn prepare_upload<'file, Fetch: RemoteMediaFetcher + Sync>(
    request: FileRequest<'file>,
    id: Uuid,
    context: &RowContext<'_, BatchRows<'_>, Fetch>,
) -> Result<FileOperation<'file>, PreparationError> {
    let chosen = select_upload(&request, &BatchJsonlFiles)?;
    let mime = chosen.content_type().unwrap_or("application/octet-stream");
    let content_type = HeaderValue::from_static(mime);
    let data = match chosen {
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
                    return Err(PreparationError::TooLarge(limits.max_json_bytes));
                }
                bytes.extend(row);
            }
            bytes
        }
    };
    let body = RequestBody::Bytes { content_type, data };
    Ok(FileOperation::Upload(request, id, body))
}
impl FileOperation<'_> {
    fn target(
        self,
        deployment: &VertexServicePrepared,
    ) -> Result<(Method, String, RequestBody), VertexFilesError> {
        let storage = &deployment.storage;
        match self {
            Self::Upload(mut request, id, body) => {
                request.custom_endpoint = deployment.custom_endpoint;
                let base = deployment.api_base.as_deref();
                let url = upload_url(&request, base, &storage.buckets, id)?;
                Ok((Method::POST, url, body))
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

pub async fn run_file<Transport: CacheTransport, Fetch>(
    deployment: &VertexServicePrepared,
    operation: FileOperation<'_>,
    deadline: Duration,
    services: &Services<'_, Transport, Fetch>,
) -> Result<VertexServiceResult, NativeError> {
    use MetadataShape::{Retrieve, Upload};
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
        Upload
    } else {
        Retrieve
    };
    let file = decode_vertex_file_metadata(&response.body, shape, services.local)?;
    Ok(VertexServiceResult::File(Box::new(file)))
}
impl VertexServicePrepared {
    pub fn files(
        config: &Config,
        environment: &BTreeMap<String, String>,
        credentials: Option<&TrustedCredentials>,
        base: Option<String>,
    ) -> Result<Self, NativeError> {
        let mut fields = credentials.cloned().unwrap_or_default().values;
        if let Some(slot) = fields.get(SLOT)
            && let Ok(index) = slot.expose_secret().parse()
            && let Some(pins) = deployment_fields(config, index)
        {
            fields.extend(trusted_snapshot(&pins).values);
        }
        let field = |key: &str| Some(fields.get(key)?.expose_secret().to_owned());
        let settings = &config.sections.vertex_credential_sources;
        let mut deployment = Self::configured(settings, base, field)?;
        let legacy = "allow_legacy_cloud_file_ids";
        let account = field("vertex_credentials")
            .or_else(|| environment.get("VERTEXAI_CREDENTIALS").cloned());
        deployment.storage = Storage {
            account: account.map(SecretString::from),
            buckets: BucketCandidates {
                deployment: field("gcs_bucket_name"),
                deployment_alias: field("bucket_name"),
                batch_environment: environment.get(GCS_BATCH_BUCKET_ENV).cloned(),
                environment: environment.get(GCS_BUCKET_ENV).cloned(),
            },
            trusted: frozen_mapping(
                field(legacy).map(|value| (legacy.to_owned(), TrustedValue::Text(value))),
            ),
        };
        Ok(deployment)
    }
}
impl MinimalEffortSupport for CatalogLookup {
    fn disables_minimal(&self, model: &str) -> bool {
        let key = self.catalog.lookup.get(model);
        let entry = key.and_then(|name| self.catalog.entries.get(name.as_ref()));
        let reasoning = entry.map(|data| &data.fields.capabilities.reasoning);
        reasoning.and_then(|settings| settings.supports_min_reasoning_effort) == Some(false)
    }
}

pub fn thinking(settings: GeminiThinkingSettings) -> ThinkingSettings {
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
