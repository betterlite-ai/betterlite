use super::{Failure, ServerState, internal};
use crate::api::managed_file_routes::native::{NativeFiles, SYSTEM, native_name};
use crate::auth::route_match::file_paths::{self, ProviderCheck};
use async_trait::async_trait;
use betterlite_azure::azure_files::client::{self, ClientSettings, Connection};
use betterlite_azure::azure_files::{self, Operation, Reply, error::AzureFilesError};
use betterlite_azure::credentials::cache::RefreshProviderCache;
use betterlite_azure::endpoints::get_client::ClientCache;
use betterlite_azure::endpoints::projection::{self, ClientIdentity, ClientKind, SessionKind};
use betterlite_core::api::assistant_read_delete::sdk_dispatch::NoSources;
use betterlite_core::api::executed_batch_input::provider::HttpGetter;
use betterlite_core::api::file_provider_write::{
    DeleteTarget, FileWriteProviders, ProviderCall, UploadTarget,
};
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::files::error::FilesError;
use betterlite_openai::files::records::{FileCreate, FileDeleted, FileObject};
use betterlite_openai::files::{self, ClientArgs, FilesApi};
use betterlite_provider::api::file_provider_selection::{self, FileProviderConfig};
use betterlite_vertex::studio_files::RequestParams;
use http::{HeaderMap, HeaderName, HeaderValue, Method};
use std::{collections::BTreeMap, future::ready, time::Duration};
use uuid::Uuid;

pub(super) struct Providers<'server>(pub &'server ServerState);

// Only an upload that entered dispatch can fail its provider lookup before files_config runs.
impl Drop for Providers<'_> {
    fn drop(&mut self) {
        let settings = &self.0.config.sections.file_upload_routing;
        file_paths::record(ProviderCheck::Upload(settings.files_settings.is_some()));
    }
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
        file_paths::record(ProviderCheck::Selected);
        let selected = file_provider_selection::file_config_selection("", provider);
        selected.filter(|config| native_name(*config, false).is_some())
    }

    async fn upload(&self, target: UploadTarget<'_, Self>) -> Result<FileObject, Failure> {
        let (call, data) = match target {
            UploadTarget::OpenAi { call, data } => (call, data),
            UploadTarget::Azure { call, data, .. } => {
                return self.azure(call, &data).await;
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
