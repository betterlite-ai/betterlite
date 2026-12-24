use std::error::Error;

use betterlite_config::api::provider_settings_list::SettingsListError;
use betterlite_error::proxy_exception::ProxyException;
use thiserror::Error;

use crate::api::file_credentials::routing::AuthorizedCredentialsError;
use crate::api::file_credentials::team::TeamCredentialError;
use crate::api::file_provider_write::FileWriteError;
use crate::api::file_storage_service::error::StorageServiceError;
use crate::api::file_storage_service::service::invalid_request;

// the upload policy's failures: LiteLLM's own ProxyException, the router port, or the key's grant
#[derive(Debug, Error)]
pub enum UploadPolicyError<SourceError, GrantError>
where
    SourceError: Error + 'static,
    GrantError: Error + 'static,
{
    #[error(transparent)]
    Proxy(Box<ProxyException>),
    #[error("the router failed to answer for model `{model}`")]
    Source {
        model: String,
        #[source]
        source: SourceError,
    },
    #[error(transparent)]
    Unauthorized(GrantError),
}

// route_create_file's failures, each carried unchanged from the layer that raised it
#[derive(Debug, Error)]
pub enum RouteError<SourceError, GrantError, WriteError, RouterError>
where
    SourceError: Error + 'static,
    GrantError: Error + 'static,
    WriteError: Error + 'static,
    RouterError: Error + 'static,
{
    #[error(transparent)]
    Policy(#[from] UploadPolicyError<SourceError, GrantError>),
    #[error(transparent)]
    Storage(#[from] StorageServiceError),
    #[error(transparent)]
    Credentials(#[from] AuthorizedCredentialsError<GrantError, SourceError>),
    #[error(transparent)]
    Team(#[from] TeamCredentialError<SourceError>),
    // get_files_provider_config's ValueError, or the AttributeError of a record that is not a map
    #[error(transparent)]
    Settings(#[from] SettingsListError),
    #[error(transparent)]
    Write(#[from] FileWriteError<WriteError>),
    // credentials["custom_llm_provider"] raises KeyError when the deployment names no provider
    #[error("the credentials for model `{model}` name no custom_llm_provider")]
    ProviderMissing { model: String },
    // _deprecated_loadbalanced_create_file's HTTPException(500) with this detail.error
    #[error("LLM Router not initialized. Ensure models added to proxy.")]
    RouterMissing,
    #[error("the router's load-balanced upload failed")]
    Router(#[source] RouterError),
}

// a policy refusal: the message and param of LiteLLM's ProxyException(type=invalid_request_error, code=400)
#[derive(Debug)]
pub(crate) struct Refusal(pub(crate) String, pub(crate) &'static str);

impl<SourceError, GrantError> From<Refusal> for UploadPolicyError<SourceError, GrantError>
where
    SourceError: Error + 'static,
    GrantError: Error + 'static,
{
    fn from(Refusal(message, param): Refusal) -> Self {
        Self::Proxy(Box::new(invalid_request(message, param)))
    }
}
