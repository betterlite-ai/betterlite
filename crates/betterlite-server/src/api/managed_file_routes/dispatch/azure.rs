use betterlite_azure::azure_files::client::{
    ClientMaterializer, ClientSettings, Connection, SelectedClient,
};
use betterlite_azure::azure_files::error::AzureFilesError;
use betterlite_azure::azure_files::{self, Operation, Reply};
use betterlite_azure::credentials::cache::RefreshProviderCache;
use betterlite_azure::endpoints::get_client::ClientCache;
use betterlite_azure::endpoints::projection::{
    ClientIdentity, ClientKind, ClientOutcome, LiteLlmParams, SessionKind,
};
use betterlite_core::api::assistant_read_delete::sdk_dispatch::NoSources;
use betterlite_openai::files::records::FileDeleted;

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
) -> Result<FileDeleted, Failure> {
    let settings = ClientSettings {
        api_base: call.api_base,
        api_version: call.api_version,
        api_key: call.api_key,
    };
    let client = Connection {
        settings,
        params: LiteLlmParams::default(),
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
