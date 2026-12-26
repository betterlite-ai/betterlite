use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use betterlite_config::loader::ConfigError;
use betterlite_config::loader::startup::process_environment;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::Section as _;
use betterlite_config::sections::azure_endpoints;
use betterlite_config::sections::resource_sdk_settings::{Raw, RawSettings, Settings};
use betterlite_config::types::ProxyTrust;
use betterlite_core::api::file_provider_read::target::{FileListing, ReadAnswer, ReadOperation};
use betterlite_core::api::file_provider_read::{
    FileProviderRead, ReadContext, ReadEntry, ReadKwargs,
};
use betterlite_core::api::file_provider_write::service::FileWrite;
use betterlite_core::api::file_provider_write::{DeleteInput, UploadInput};
use betterlite_core::api::resource_sdk_settings::ResourceSdkSettings;
use betterlite_env::EnvError;
use betterlite_http::client_kind::ClientKind;
use betterlite_http::error::HttpError;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::catalog::{BundledCatalog, ModelCatalog};
use betterlite_models::controls::call_params::TrustedCredentials;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;
use betterlite_openai::files::FilesApi;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use chrono::Utc;
use pyo3::PyErr;
use pyo3::exceptions::{PyRuntimeError, PyValueError};
use serde::Deserialize;
use tokio::sync::Mutex as AsyncMutex;
use uuid::Uuid;

use crate::file_calls::convert::{Call, ConvertError};
use crate::file_calls::dispatch::FileCallDispatch;
use crate::file_calls::error::{read_failure, write_failure};

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct SessionWire {
    environment: Option<BTreeMap<String, String>>,
    settings: RawSettings,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum SessionError {
    #[error("the file call settings are not valid JSON: {0}")]
    Json(#[source] serde_json::Error),
    #[error("the proxy environment could not be read: {0}")]
    Proxy(#[source] EnvError),
    #[error("the outbound http client could not be built: {0}")]
    Client(#[source] HttpError),
    #[error("the file call settings could not be read: {0}")]
    Settings(#[source] ConfigError),
}

impl From<SessionError> for PyErr {
    fn from(error: SessionError) -> Self {
        PyValueError::new_err(error.to_string())
    }
}

pub(crate) struct FileCallCore {
    client: ProxiedClient,
    settings: Settings,
    environment: BTreeMap<String, String>,
    endpoints: azure_endpoints::Settings,
    catalog: Arc<ModelCatalog>,
    known_models: BTreeSet<String>,
    custom_providers: BTreeSet<String>,
    registry: JSONProviderRegistry,
    policies: ProviderPolicies,
    globals: GlobalCredentials,
    secrets: LiveSecrets,
}

enum WriteInput<'input> {
    Upload(&'input UploadInput<(), ()>),
    Delete(&'input DeleteInput<(), ()>),
}

impl FileCallCore {
    pub(crate) fn build(text: &str) -> Result<Self, SessionError> {
        let wire: SessionWire = serde_json::from_str(text).map_err(SessionError::Json)?;
        let environment = wire.environment.unwrap_or_else(process_environment);
        let settings = Raw {
            settings: wire.settings,
        }
        .convert(&environment)
        .map_err(SessionError::Settings)?;
        let endpoints = azure_endpoints::Raw::default()
            .convert(&environment)
            .map_err(SessionError::Settings)?;
        let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &environment)
            .map_err(SessionError::Proxy)?;
        let client = ProxiedClient::outbound(&Arc::new(policy)).map_err(SessionError::Client)?;
        let globals = GlobalCredentials {
            api_key: settings.api_key.clone(),
            api_base: settings.api_base.clone(),
            xai_key: None,
            inception_key: None,
            lemonade_key: None,
        };
        Ok(Self {
            client,
            settings,
            environment: environment.clone(),
            endpoints,
            catalog: BundledCatalog::default().get(),
            known_models: BTreeSet::new(),
            custom_providers: BTreeSet::new(),
            registry: JSONProviderRegistry::load(),
            policies: ProviderPolicies::default(),
            globals,
            secrets: LiveSecrets {
                lookup: Arc::new(SecretLookup::environment_only()),
                environment: Arc::new(AsyncMutex::new(environment)),
            },
        })
    }

    fn dispatch(&self) -> FileCallDispatch {
        FileCallDispatch {
            openai: FilesApi {
                transport: self.client.clone(),
                boundaries: Uuid::new_v4,
            },
            client: self.client.clone(),
            environment: self.environment.clone(),
            endpoints: self.endpoints.clone(),
        }
    }

    fn resolution(&self) -> ResolutionContext<'_> {
        ResolutionContext {
            catalog: self.catalog.as_ref(),
            known_model_names: &self.known_models,
            custom_providers: &self.custom_providers,
            environment: &self.environment,
            registry: self.registry.clone(),
            policies: self.policies.clone(),
            globals: self.globals.clone(),
        }
    }

    pub(crate) async fn call(&self, call: &Call, mode: ClientKind) -> Result<String, PyErr> {
        match call {
            Call::Create(input) => self.write(WriteInput::Upload(input), mode).await,
            Call::Delete(input) => self.write(WriteInput::Delete(input), mode).await,
            Call::Retrieve(read) => {
                let operation = ReadOperation::Retrieve {
                    file_id: &read.file_id,
                };
                self.read(mode, operation, &read.kwargs, &read.trusted)
                    .await
            }
            Call::List(read) => {
                let operation = ReadOperation::List {
                    purpose: read.purpose.as_deref(),
                };
                self.read(mode, operation, &read.kwargs, &read.trusted)
                    .await
            }
        }
    }

    async fn write(&self, input: WriteInput<'_>, mode: ClientKind) -> Result<String, PyErr> {
        let resolution = self.resolution();
        let service = FileWrite {
            providers: self.dispatch(),
            settings: ResourceSdkSettings::from(&self.settings),
            resolution: &resolution,
            clock: || Utc::now().fixed_offset(),
            call_ids: Uuid::new_v4,
            secrets: self.secrets.clone(),
        };
        match input {
            WriteInput::Upload(upload) => {
                let value = service
                    .create_file(mode, upload)
                    .await
                    .map_err(|error| PyErr::from(write_failure(&error)))?;
                serde_json::to_string(&value)
                    .map_err(|source| PyErr::from(ConvertError::Answer(source)))
            }
            WriteInput::Delete(delete) => {
                let value = service
                    .delete_file(mode, delete)
                    .await
                    .map_err(|error| PyErr::from(write_failure(&error)))?;
                serde_json::to_string(&value)
                    .map_err(|source| PyErr::from(ConvertError::Answer(source)))
            }
        }
    }

    async fn read(
        &self,
        mode: ClientKind,
        operation: ReadOperation<'_>,
        kwargs: &ReadKwargs,
        trusted: &TrustedCredentials,
    ) -> Result<String, PyErr> {
        let service = FileProviderRead {
            dispatch: self.dispatch(),
            settings: self.settings.clone(),
            clock: || Utc::now().fixed_offset(),
            call_ids: Uuid::new_v4,
            secrets: self.secrets.clone(),
        };
        let context: ReadContext<'_, ()> = ReadContext {
            trusted: Some(trusted),
            client: None,
            logger: None,
        };
        let answer = service
            .run(entry_of(mode), operation, kwargs, context)
            .await
            .map_err(|error| PyErr::from(read_failure(&error)))?;
        let serialized = match (operation, answer) {
            (ReadOperation::Retrieve { .. }, ReadAnswer::File(object)) => {
                serde_json::to_string(&object)
            }
            (ReadOperation::List { .. }, ReadAnswer::Listing(FileListing::Page(page))) => {
                serde_json::to_string(&page)
            }
            (ReadOperation::Retrieve { .. }, ReadAnswer::Listing(_)) => {
                return Err(PyRuntimeError::new_err(
                    "file_retrieve answered with a file list",
                ));
            }
            (
                ReadOperation::List { .. },
                ReadAnswer::File(_) | ReadAnswer::Listing(FileListing::Files(_)),
            ) => {
                return Err(PyRuntimeError::new_err(
                    "file_list answered with another reply kind",
                ));
            }
        };
        serialized.map_err(|source| PyErr::from(ConvertError::Answer(source)))
    }
}

const fn entry_of(mode: ClientKind) -> ReadEntry {
    match mode {
        ClientKind::Sync => ReadEntry::Sync,
        ClientKind::Asynchronous => ReadEntry::Async,
    }
}
