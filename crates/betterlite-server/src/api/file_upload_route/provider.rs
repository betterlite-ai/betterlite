use super::{Failure, internal};
use async_trait::async_trait;
use betterlite_azure::azure_files::client::{Opened, SelectedClient, auth::FileAuth};
use betterlite_azure::azure_files::{self, Operation, Reply, error::AzureFilesError};
use betterlite_azure::endpoints::projection::ClientKind;
use betterlite_core::api::executed_batch_input::provider::HttpGetter;
use betterlite_core::api::file_provider_write::{DeleteTarget, FileWriteProviders, UploadTarget};
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::files::error::FilesError;
use betterlite_openai::files::records::{FileCreate, FileDeleted, FileObject};
use betterlite_openai::files::{
    ClientArgs, FilesApi, FilesClient, get_openai_client, select_client,
};
use http::{HeaderMap, HeaderName, HeaderValue, Method};
use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::time::Duration;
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
        let azure = matches!(&target, UploadTarget::Azure { .. });
        let (call, data) = match target {
            UploadTarget::OpenAi { call, data } | UploadTarget::Azure { call, data, .. } => {
                (call, data)
            }
            UploadTarget::Config(_) => return Err(internal("unsupported file configuration")),
        };
        let args = ClientArgs {
            api_base: call.api_base,
            api_key: call.api_key,
            organization: call.organization,
            timeout: None,
            max_retries: None,
        };
        let client = select_client(get_openai_client(args, None, true).map_err(internal)?, true)
            .map_err(internal)?;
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
        client: FilesClient,
        version: Option<String>,
        data: &FileCreate,
    ) -> Result<FileObject, Failure> {
        let auth = FileAuth::ApiKey(client.api_key.clone());
        let selected = SelectedClient::new(client, &auth, version, ClientKind::AsyncAzureOpenAi)
            .map_err(internal)?;
        let opened = Opened {
            client: selected,
            is_async: true,
        };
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
