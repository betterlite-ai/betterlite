use super::{Failure, internal};
use async_trait::async_trait;
use betterlite_azure::azure_files::client::auth::FileAuth;
use betterlite_azure::azure_files::client::{Opened, SelectedClient};
use betterlite_azure::azure_files::{self, Operation, Reply};
use betterlite_azure::endpoints::projection::ClientKind;
use betterlite_core::api::executed_batch_input::provider::FilesApiProbe;
use betterlite_core::api::file_provider_write::{DeleteTarget, FileWriteProviders, UploadTarget};
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::files::error::FilesError;
use betterlite_openai::files::records::{FileCreate, FileDeleted, FileObject};
use betterlite_openai::files::{
    ClientArgs, FilesApi, FilesClient, get_openai_client, select_client,
};
use http::header::{AUTHORIZATION, HeaderValue};
use http::{HeaderMap, Method};
use std::time::Duration;
use uuid::Uuid;

pub(super) struct Providers(pub ProxiedClient);

#[async_trait]
impl FilesApiProbe for Providers {
    async fn lacks_files_api(&self, api_base: &str, api_key: Option<&str>) -> bool {
        let Ok(url) = format!("{}/files", api_base.trim_end_matches('/')).parse() else {
            return false;
        };
        let mut headers = HeaderMap::new();
        if let Some(key) = api_key.filter(|text| !text.is_empty())
            && let Ok(mut value) = HeaderValue::from_str(&format!("Bearer {key}"))
        {
            value.set_sensitive(true);
            headers.insert(AUTHORIZATION, value);
        }
        self.0
            .send(OutboundRequest {
                method: Method::GET,
                url,
                headers,
                body: RequestBody::Empty,
                query: Vec::new(),
                deadline: Duration::from_secs(5),
            })
            .await
            .is_ok_and(|response| response.response.status().as_u16() == 404)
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
        files.create_file(&client, &data).await.map_err(|error| {
            if let FilesError::Status(status) = error {
                Failure::Http {
                    status: status.status,
                    detail: status.message,
                }
            } else {
                internal(error)
            }
        })
    }

    async fn delete(&self, _target: DeleteTarget<'_, Self>) -> Result<FileDeleted, Failure> {
        Err(internal("upload does not delete files"))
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
        let reply = azure_files::call(&opened, &self.0, Operation::Create(data))
            .await
            .map_err(internal)?;
        let Reply::Object(file) = reply else {
            return Err(internal("expected file object"));
        };
        Ok(file)
    }
}
