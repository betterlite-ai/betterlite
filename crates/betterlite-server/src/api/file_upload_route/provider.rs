use super::{Failure, internal};
use async_trait::async_trait;
use betterlite_azure::azure_files::client::{Opened, SelectedClient, auth::FileAuth};
use betterlite_azure::azure_files::{self, Operation, Reply, error::AzureFilesError};
use betterlite_azure::azure_urls::{EndpointSelection, select_base_url_or_endpoint};
use betterlite_azure::endpoints::projection::ClientKind;
use betterlite_core::api::executed_batch_input::provider::HttpGetter;
use betterlite_core::api::file_provider_write::{DeleteTarget, FileWriteProviders, UploadTarget};
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::files::error::FilesError;
use betterlite_openai::files::records::{FileCreate, FileDeleted, FileObject};
use betterlite_openai::files::{self, ClientArgs, FilesApi, FilesClient};
use http::{HeaderMap, HeaderName, HeaderValue, Method};
use std::{collections::BTreeMap, future::ready, time::Duration};
use uuid::Uuid;

pub(super) struct Providers(pub ProxiedClient);

#[async_trait]
impl HttpGetter for &Providers {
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
        let answer = self.0.send(request).await.map_err(internal)?;
        Ok(answer.response.status().as_u16())
    }
}

impl FileWriteProviders for Providers {
    type Logger = ();
    type Client = ();
    type Config = ProviderId;
    type Error = Failure;

    fn files_config(&self, _provider: ProviderId) -> Option<ProviderId> {
        None
    }

    async fn upload(&self, target: UploadTarget<'_, Self>) -> Result<FileObject, Failure> {
        let (mut call, data, azure) = match target {
            UploadTarget::OpenAi { call, data } => (call, data, false),
            UploadTarget::Azure { call, data, .. } => (call, data, true),
            UploadTarget::Config(_) => return Err(internal("unsupported file configuration")),
        };
        if azure {
            let endpoint = select_base_url_or_endpoint(EndpointSelection {
                azure_endpoint: call.api_base,
                base_url: None,
            });
            call.api_base = endpoint
                .azure_endpoint
                .map(|base| format!("{}/openai", base.trim_end_matches('/')))
                .or(endpoint.base_url);
        }
        let args = ClientArgs {
            api_base: call.api_base,
            api_key: call.api_key,
            organization: call.organization,
            timeout: None,
            max_retries: None,
        };
        let selected = files::get_openai_client(args, None, true).map_err(internal)?;
        let client = files::select_client(selected, true).map_err(internal)?;
        if azure {
            return self.azure(client, call.api_version, &data).await;
        }
        let files = FilesApi {
            transport: self.0.clone(),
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
impl Providers {
    async fn azure(
        &self,
        files: FilesClient,
        version: Option<String>,
        data: &FileCreate,
    ) -> Result<FileObject, Failure> {
        let auth = FileAuth::ApiKey(files.api_key.clone());
        let client = SelectedClient::new(files, &auth, version, ClientKind::AsyncAzureOpenAi)
            .map_err(internal)?;
        let is_async = client.is_async();
        let opened = Opened { client, is_async };
        match azure_files::call(&opened, &self.0, Operation::Create(data)).await {
            Ok(Reply::Object(file)) => Ok(file),
            Ok(Reply::Content(_) | Reply::Page(_) | Reply::Deleted(_)) => {
                Err(internal("expected file object"))
            }
            Err(AzureFilesError::Files { source }) => Err(files_error(source)),
            Err(error) => Err(internal(error)),
        }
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
