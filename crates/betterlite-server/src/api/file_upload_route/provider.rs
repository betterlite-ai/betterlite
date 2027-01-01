use super::{Failure, ServerState, internal};
use crate::api::file_content_route::catalog::file_pins;
use crate::api::managed_file_routes::native::{NativeFiles, SYSTEM, native_name, vertex_file};
use crate::server::chat_setup::vertex_embedding::{media_clock, vertex_credential_cache};
use async_trait::async_trait;
use betterlite_azure::azure_files::client::{self, ClientSettings, Connection};
use betterlite_azure::azure_files::{self, Operation, Reply, error::AzureFilesError};
use betterlite_azure::credentials::cache::RefreshProviderCache;
use betterlite_azure::endpoints::get_client::ClientCache;
use betterlite_azure::endpoints::projection::{self, ClientIdentity, ClientKind, SessionKind};
use betterlite_config::sections::vertex_schema_shaping::Settings;
use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::assistant_read_delete::sdk_dispatch::NoSources;
use betterlite_core::api::executed_batch_input::provider::HttpGetter;
use betterlite_core::api::file_provider_write::{ConfigUpload, FileWriteError};
use betterlite_core::api::file_provider_write::{
    DeleteTarget, FileWriteProviders, ProviderCall, UploadTarget,
};
use betterlite_core::api::resource_sdk_settings::timeout::TimeoutValue;
use betterlite_core::api::vertex_service_bindings::BatchProjection;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_models::decisions::Json;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::files::error::FilesError;
use betterlite_openai::files::records::{FileCreate, FileDeleted, FileObject};
use betterlite_openai::files::{self, ClientArgs, FilesApi};
use betterlite_prompts::media_fetch::fetcher::Fetcher;
use betterlite_prompts::media_metadata::{FileBody, FileData};
use betterlite_provider::api::file_provider_selection::{self, FileProviderConfig};
use betterlite_provider::bedrock_dispatch::runtime::user_urls;
use betterlite_provider::vertex_dispatch::runtime::CatalogLookup;
use betterlite_provider::vertex_service_dispatch::VertexServicePrepared;
use betterlite_provider::vertex_service_dispatch::files::{
    BatchRows, FileOperation, PreparationError, file_deployment, prepare_upload, thinking,
};
use betterlite_vertex::studio_files::RequestParams;
use betterlite_vertex::{
    gemini_media::gcs_metadata::GcsDeps, gemini_options::defaults::OptionSettings,
    vertex_batch_upload::rows::RowContext, vertex_files::FileRequest,
};
use http::{HeaderMap, HeaderName, HeaderValue, Method};
use secrecy::ExposeSecret;
use std::sync::Arc;
use std::{collections::BTreeMap, future::ready, time::Duration};
use uuid::Uuid;

pub(super) struct Providers<'server>(pub &'server ServerState);

// With arbitrary_precision, a fractional JSON number reaches an untagged enum as a map.
pub(super) fn scalar_timeout(
    field: &str,
    value: Option<Json>,
) -> Result<Option<TimeoutValue>, Failure> {
    let seconds = match value {
        None | Some(Json::Null) => return Ok(None),
        Some(Json::Text(text)) => Some(TimeoutValue::String(text)),
        Some(Json::Number(number)) => number.as_f64().map(TimeoutValue::Number),
        Some(Json::Bool(_) | Json::List(_) | Json::Object(_)) => None,
    };
    seconds
        .map(Some)
        .ok_or_else(|| internal(format!("Invalid {field}")))
}

#[async_trait]
impl HttpGetter for &Providers<'_> {
    type Error = Failure;

    async fn get(
        &self,
        url: &str,
        headers: Option<&BTreeMap<String, String>>,
        timeout_seconds: f64,
    ) -> Result<u16, Failure> {
        let mut wire = HeaderMap::new();
        for (name, value) in headers.into_iter().flatten() {
            let key = HeaderName::from_bytes(name.as_bytes()).map_err(internal)?;
            let mut field = HeaderValue::from_str(value).map_err(internal)?;
            field.set_sensitive(true);
            wire.insert(key, field);
        }
        let request = OutboundRequest {
            method: Method::GET,
            url: url.parse().map_err(internal)?,
            headers: wire,
            body: RequestBody::Empty,
            query: Vec::new(),
            deadline: Duration::try_from_secs_f64(timeout_seconds).map_err(internal)?,
        };
        let answer = self.0.shared.client.send(request).await.map_err(internal)?;
        Ok(answer.response.status().as_u16())
    }
}

impl FileWriteProviders for Providers<'_> {
    type Logger = ();
    type Client = ();
    type Config = FileProviderConfig;
    type Error = Failure;

    fn files_config(&self, provider: ProviderId) -> Option<Self::Config> {
        let selected = file_provider_selection::file_config_selection("", provider);
        selected.filter(|config| {
            *config == FileProviderConfig::VertexAi || native_name(*config, false).is_some()
        })
    }

    async fn upload(&self, target: UploadTarget<'_, Self>) -> Result<FileObject, Failure> {
        let (call, data) = match target {
            UploadTarget::OpenAi { call, data } => (call, data),
            UploadTarget::Azure { call, data, .. } => {
                return self.azure(call, &data).await;
            }
            UploadTarget::Config(upload) if upload.config == FileProviderConfig::VertexAi => {
                return self.vertex(upload).await;
            }
            UploadTarget::Config(upload) => {
                let api_key = upload.api_key.cloned();
                let api_base = upload.api_base.map(str::to_owned);
                let files = NativeFiles {
                    runtime: SYSTEM,
                    config: &self.0.config,
                    client: &self.0.shared.client,
                    provider: upload.config,
                    params: RequestParams { api_key, api_base },
                    timeout: upload.timeout,
                };
                let reply = files.upload(upload.data).await;
                return reply.map_err(FilesError::from).map_err(files_error);
            }
        };
        let args = ClientArgs {
            api_base: call.api_base,
            api_key: call.api_key,
            organization: call.organization,
            timeout: None,
            max_retries: None,
        };
        let selected = files::get_openai_client(args, None, true).map_err(internal)?;
        let client = files::select_client(selected, true).map_err(internal)?;
        let files = FilesApi {
            transport: self.0.shared.client.clone(),
            boundaries: Uuid::new_v4,
        };
        files.create_file(&client, &data).await.map_err(files_error)
    }

    fn delete(
        &self,
        _target: DeleteTarget<'_, Self>,
    ) -> impl Future<Output = Result<FileDeleted, Failure>> + Send {
        ready(Err(internal("upload does not delete files")))
    }
}
impl Providers<'_> {
    async fn vertex(&self, upload: ConfigUpload<'_, Self>) -> Result<FileObject, Failure> {
        let (config, shared) = (&self.0.config, &self.0.shared);
        // Direct uploads carry a trusted snapshot even when using environment defaults.
        let Some(mut snapshot) = upload.params.credentials.clone() else {
            return Err(internal(FileWriteError::<Failure>::UnsupportedUpload {
                provider: ProviderId::VertexAi.to_string(),
            }));
        };
        let (base, fallback_key) = if file_pins(shared, &mut snapshot).map_err(internal)? {
            (None, None)
        } else {
            (upload.api_base.map(str::to_owned), upload.api_key.cloned())
        };
        let mut entry = file_deployment(config, &shared.environment, Some(&snapshot), base)
            .map_err(internal)?;
        entry.storage.api_key = snapshot.values.remove("api_key").or(fallback_key);
        entry.storage.headers = upload.headers.into_iter().collect();
        let file = FileData::Tuple3 {
            filename: upload.data.file.filename,
            content: FileBody::Bytes(upload.data.file.data),
            content_type: upload.data.file.content_type,
        };
        let model = snapshot.values.get("model");
        let request = FileRequest {
            file: &file,
            purpose: upload.data.purpose,
            deployment_model: model.map(ExposeSecret::expose_secret),
            passthrough: upload.params.passthrough.unwrap_or_default(),
            custom_endpoint: entry.custom_endpoint,
        };
        let (transport, tokens) = (&shared.client, &vertex_credential_cache(self.0));
        let deps = GcsDeps { transport, tokens };
        let operation = self.translate(request, &entry, deps).await?;
        let task = vertex_file(&entry, operation, &upload.timeout, transport, tokens);
        Ok(*task
            .await
            .map_err(|error| files_error(FilesError::from(error)))?)
    }
    async fn translate<'call>(
        &self,
        request: FileRequest<'_>,
        entry: &'call VertexServicePrepared,
        deps: GcsDeps<'_>,
    ) -> Result<FileOperation<'call>, Failure> {
        let config = &self.0.config;
        let client = self.0.shared.client.clone();
        let size = config.sections.image_url_download.max_download_size_mb;
        let fetcher =
            Fetcher::new(client, user_urls(config), size, media_clock()).map_err(internal)?;
        let cache = &DualLocalCache::with_clock(media_clock()).map_err(internal)?;
        let (limits, gcs) = (ApiLimits::default(), Some(deps));
        let projection = BatchProjection { limits, cache };
        let rows = BatchRows { projection, gcs };
        let catalog = Arc::clone(&self.0.shared.model_cost.load().catalog);
        let lookup = CatalogLookup { catalog };
        let context = RowContext {
            mappers: &rows,
            fetcher: &fetcher,
            capabilities: &lookup,
            options: &OptionSettings::default(),
            schema: &Settings::default(),
            thinking: &thinking(self.0.executor.vertex_dispatch_settings.thinking),
            support: &lookup,
            modify_params: true,
        };
        let prepared = prepare_upload(request, entry, (self.0.executor.next_id)(), &context).await;
        prepared.map_err(|error| match error {
            PreparationError::File(source) => Failure::Provider {
                status: source.status_code().unwrap_or(500),
                message: source.to_string(),
            },
            PreparationError::Row(_) | PreparationError::TooLarge(_) => internal(error),
        })
    }
    async fn azure(&self, call: ProviderCall, data: &FileCreate) -> Result<FileObject, Failure> {
        let opened = Connection {
            settings: ClientSettings {
                api_key: call.api_key,
                api_base: call.api_base,
                api_version: call.api_version,
            },
            params: projection::LiteLlmParams::default(),
            provider: None,
            supplied: None,
            is_async: true,
            endpoints: &self.0.config.sections.azure_endpoints,
            environment: &self.0.shared.environment,
            sources: &NoSources,
            session: SessionKind::Dedicated,
            refresh_enabled: false,
            cache: &mut Uncached,
            refresh: &mut RefreshProviderCache::new(&NoSources),
            materializer: &Uncached,
        }
        .open()
        .map_err(internal)?;
        match azure_files::call(&opened, &self.0.shared.client, Operation::Create(data)).await {
            Ok(Reply::Object(file)) => Ok(file),
            Ok(Reply::Content(_) | Reply::Page(_) | Reply::Deleted(_)) => {
                Err(internal("expected file object"))
            }
            Err(AzureFilesError::Files { source }) => Err(files_error(source)),
            Err(error) => Err(internal(error)),
        }
    }
}

pub(super) struct Uncached;
impl ClientCache for Uncached {
    fn get(&self, _identity: &ClientIdentity) -> Option<ClientKind> {
        None
    }
    fn set(&mut self, _identity: ClientIdentity, _kind: ClientKind, _owned: bool) {}
}
impl client::ClientMaterializer for Uncached {
    fn materialize(
        &self,
        _outcome: &projection::ClientOutcome<'_>,
    ) -> Result<Option<client::SelectedClient>, AzureFilesError> {
        Ok(None)
    }
}

fn files_error(error: FilesError) -> Failure {
    let FilesError::Status(details) = error else {
        return internal(error);
    };
    Failure::Provider {
        status: details.status,
        message: details.message,
    }
}
