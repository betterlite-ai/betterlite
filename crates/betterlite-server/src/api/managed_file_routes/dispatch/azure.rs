use betterlite_azure::azure_files::client::{
    ClientMaterializer, ClientSettings, Connection, SelectedClient,
};
use betterlite_azure::azure_files::error::AzureFilesError;
use betterlite_azure::azure_files::{self, Operation, Reply};
use betterlite_azure::azure_urls::AuthParams;
use betterlite_azure::credentials::cache::RefreshProviderCache;
use betterlite_azure::endpoints::get_client::ClientCache;
use betterlite_azure::endpoints::projection::{
    ClientIdentity, ClientKind, ClientOutcome, LiteLlmParams, SessionKind,
};
use betterlite_core::api::assistant_read_delete::sdk_dispatch::NoSources;
use betterlite_core::api::file_provider_write::DeleteParams;
use betterlite_openai::files::records::FileDeleted;
use secrecy::ExposeSecret as _;

use super::{Failure, ProviderCall, ServerState, files_error, refused};

struct Dedicated;

impl ClientCache for Dedicated {
    fn get(&self, _identity: &ClientIdentity) -> Option<ClientKind> {
        None
    }
    fn set(&mut self, _identity: ClientIdentity, _kind: ClientKind, _owned: bool) {}
}

impl ClientMaterializer for Dedicated {
    fn materialize(
        &self,
        _outcome: &ClientOutcome<'_>,
    ) -> Result<Option<SelectedClient>, AzureFilesError> {
        Ok(None)
    }
}

pub(super) async fn delete(
    server: &ServerState,
    call: ProviderCall,
    id: &str,
    params: DeleteParams<'_>,
) -> Result<FileDeleted, Failure> {
    let settings = ClientSettings {
        api_base: call.api_base,
        api_version: call.api_version,
        api_key: call.api_key,
    };
    let client = Connection {
        settings,
        params: authentication(&params),
        is_async: true,
        supplied: None,
        provider: None,
        session: SessionKind::Dedicated,
        endpoints: &server.config.sections.azure_endpoints,
        environment: &server.shared.environment,
        sources: &NoSources,
        refresh_enabled: false,
        cache: &mut Dedicated,
        materializer: &Dedicated,
        refresh: &mut RefreshProviderCache::new(&NoSources),
    }
    .open()
    .map_err(|error| refused(500, &error))?;
    let result = azure_files::call(&client, &server.shared.client, Operation::Delete(id)).await;
    match result {
        Ok(Reply::Deleted(deleted)) => Ok(deleted),
        Ok(Reply::Object(_) | Reply::Page(_) | Reply::Content(_)) => {
            Err(refused(500, &"Expected a file deletion result"))
        }
        Err(AzureFilesError::Files { source }) => Err(files_error(source)),
        Err(error) => Err(refused(500, &error)),
    }
}

fn authentication(params: &DeleteParams<'_>) -> LiteLlmParams {
    let secret = |name: &str| {
        params
            .credentials
            .and_then(|trusted| trusted.values.get(name))
            .cloned()
    };
    let text = |name: &str| secret(name).map(|value| value.expose_secret().to_owned());
    LiteLlmParams {
        azure_ad_token: secret("azure_ad_token"),
        auth: AuthParams {
            tenant_id: text("tenant_id"),
            client_id: text("client_id"),
            client_secret: secret("client_secret"),
            azure_username: text("azure_username"),
            azure_password: secret("azure_password"),
            azure_scope: text("azure_scope"),
        },
        max_retries: None,
        timeout: None,
    }
}
