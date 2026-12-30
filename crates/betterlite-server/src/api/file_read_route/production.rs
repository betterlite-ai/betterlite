use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::types::Config;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::file_provider_read::FileProviderRead;
use betterlite_core::api::file_provider_read::error::FileReadError;
use betterlite_core::api::file_provider_read::target::{
    CompatibleRead, FileListing, FileReadDispatch, ReadAnswer, ReadOperation, ReadTarget,
};
use betterlite_core::api::file_provider_read::{ReadContext, ReadEntry};
use betterlite_core::api::file_read_route::ListedResponse;
use betterlite_core::api::resource_sdk_settings::timeout::FineTuningTimeout;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::files::error::FilesError;
use betterlite_openai::files::records::FileQuery;
use betterlite_openai::files::{
    ClientArgs, FilesApi, FilesClient, get_openai_client, select_client,
};
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_provider::api::file_provider_selection::{
    FileProviderConfig, file_config_selection,
};
use betterlite_redact::secret::Redactor;
use betterlite_vertex::studio_files::RequestParams;
use chrono::Utc;
use thiserror::Error;
use uuid::Uuid;

use self::catalog::{ConfigCatalog, ConfigGrants};
use super::errors;
use super::ports::{
    FileReadFailure, FileReadHooks, FileReadSdk, FileReadState, FileReply, Operation, ReadCall,
    ReadKey,
};
use crate::api::file_content_route::catalog::file_pins;
use crate::api::managed_file_routes::native::{
    AdapterError, NativeFiles, SYSTEM, native_name, vertex_file,
};
use crate::pre_call_step::{PreCallSettings, PreCallStep};
use crate::server::chat_setup::vertex_embedding::credential_parts;
use crate::state::shared::Shared;
use betterlite_provider::vertex_service_dispatch::files::{FileOperation, file_deployment};
use betterlite_vertex::token_cache::CredentialCache;
use std::collections::BTreeMap;

pub(crate) mod catalog;

pub(crate) type ProductionState = FileReadState<ConfigCatalog, ConfigGrants>;

#[cfg_attr(test, mutants::skip)]
pub(crate) fn state(
    config: &Config,
    shared: &Arc<Shared>,
    redactor: Arc<Redactor>,
) -> ProductionState {
    // LiteLLM leaves llm_router None when the model list is empty, and every router-based branch answers for that
    let catalog = (!config.model_list.is_empty()).then(|| {
        Arc::new(ConfigCatalog {
            config: config.clone(),
            shared: Arc::clone(shared),
        })
    });
    FileReadState {
        pre_call: Arc::new(PreCallStep::<ReadKey>::standalone(
            PreCallSettings::default(),
            redactor,
        )),
        sdk: Arc::new(server_sdk(config, shared)),
        catalog,
        grants: Arc::new(ConfigGrants {
            max_recurse_depth: config.sections.database_reencryption.max_recurse_depth,
        }),
        hooks: Arc::new(NoHooks),
        managed_files: None,
        require_managed_files: config.sections.file_upload_options.require_managed_files,
        request_body: config.sections.request_body,
        limits: ApiLimits::default(),
        detailed_timing: config.sections.detailed_timing,
        version: String::from(env!("CARGO_PKG_VERSION")),
    }
}

pub(super) fn server_sdk(config: &Config, shared: &Arc<Shared>) -> ServerSdk {
    let (clock, executor) = credential_parts(config, &shared.client, &shared.aws_credentials);
    ServerSdk {
        reads: FileProviderRead {
            dispatch: ServerReadDispatch {
                config: config.clone(),
                shared: Arc::clone(shared),
                vertex: CredentialCache::new(clock, executor),
                environment: shared.environment.clone(),
                files: FilesApi {
                    transport: shared.client.clone(),
                    boundaries: Uuid::new_v4,
                },
            },
            settings: config.sections.resource_sdk_settings.clone(),
            clock: || Utc::now().fixed_offset(),
            call_ids: Uuid::new_v4,
            secrets: shared.live_secrets.clone(),
        },
    }
}

pub(super) struct ServerSdk {
    pub(super) reads: FileProviderRead<ServerReadDispatch>,
}

// as visible as ServerSdk.reads, which the route's tests inspect for its live secrets
#[derive(Debug, Error)]
pub(super) enum ServerReadError {
    #[error(transparent)]
    Files(#[from] FilesError),
    #[error(transparent)]
    Vertex(#[from] AdapterError),
    #[error("the {config} file call is not implemented in this build")]
    Unbuilt { config: &'static str },
    #[error("{0}")]
    Catalog(Box<ProxyException>),
}

pub(super) struct ServerReadDispatch {
    // the route's tests swap in a recording token source to see which account a call signs with
    pub(super) vertex: CredentialCache,
    environment: BTreeMap<String, String>,
    config: Config,
    shared: Arc<Shared>,
    files: FilesApi<ProxiedClient>,
}

fn compatible_client(read: &CompatibleRead) -> Result<FilesClient, FilesError> {
    let timeout = match read.mode.timeout {
        FineTuningTimeout::Seconds(seconds) => Duration::try_from_secs_f64(seconds).ok(),
        FineTuningTimeout::Structured(phases) => phases
            .read
            .or(phases.connect)
            .or(phases.write)
            .or(phases.pool)
            .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok()),
    };
    let args = ClientArgs {
        api_key: read.api_key.clone(),
        api_base: Some(read.api_base.clone()),
        timeout,
        max_retries: read.max_retries.and_then(|count| u32::try_from(count).ok()),
        organization: read.organization.clone(),
    };
    let asynchronous = read.mode.is_async;
    let client = get_openai_client(args, None, asynchronous)?;
    select_client(client, asynchronous)
}

impl FileReadDispatch for ServerReadDispatch {
    type Config = FileProviderConfig;
    type Client = ();
    type Error = ServerReadError;

    fn files_config(&self, provider: ProviderId) -> Option<Self::Config> {
        file_config_selection("", provider)
    }

    async fn read(
        &self,
        target: ReadTarget<'_, Self::Config, Self::Client>,
        operation: ReadOperation<'_>,
    ) -> Result<ReadAnswer, Self::Error> {
        match target {
            ReadTarget::Compatible(read) => self.read_compatible(&read, operation).await,
            ReadTarget::Azure(_) => Err(ServerReadError::Unbuilt { config: "azure" }),
            ReadTarget::Generic(read)
                if read.config == FileProviderConfig::VertexAi
                    && let ReadOperation::Retrieve { file_id } = operation =>
            {
                let env = &self.environment;
                let mut pins = read.trusted.cloned().unwrap_or_default();
                file_pins(&self.shared, &mut pins).map_err(ServerReadError::Catalog)?;
                let mut entry = file_deployment(&self.config, env, Some(&pins), None)
                    .map_err(AdapterError::from)?;
                entry.storage.api_key = pins.values.get("api_key").cloned().or(read.api_key);
                entry.storage.headers = read.headers;
                let metadata = FileOperation::Metadata(file_id);
                let client = &self.files.transport;
                let call = vertex_file(&entry, metadata, &read.mode.timeout, client, &self.vertex);
                Ok(ReadAnswer::File(call.await?))
            }
            ReadTarget::Generic(read) if native_name(read.config, false).is_some() => {
                let api_key = read.api_key;
                let api_base = read.api_base;
                let files = NativeFiles {
                    runtime: SYSTEM,
                    config: &self.config,
                    client: &self.files.transport,
                    provider: read.config,
                    params: RequestParams { api_key, api_base },
                    timeout: read.mode.timeout,
                };
                Ok(files.read(operation).await.map_err(FilesError::from)?)
            }
            ReadTarget::Generic(read) => Err(ServerReadError::Unbuilt {
                config: read.config.class_name(),
            }),
        }
    }
}

impl ServerReadDispatch {
    async fn read_compatible(
        &self,
        read: &CompatibleRead,
        operation: ReadOperation<'_>,
    ) -> Result<ReadAnswer, ServerReadError> {
        let client = compatible_client(read)?;
        match operation {
            ReadOperation::Retrieve { file_id } => Ok(ReadAnswer::File(Box::new(
                self.files.retrieve_file(&client, file_id).await?,
            ))),
            ReadOperation::List { purpose } => {
                Ok(ReadAnswer::Listing(FileListing::Page(Box::new(
                    self.files
                        .list_files(
                            &client,
                            &FileQuery {
                                purpose: purpose.map(str::to_owned),
                            },
                        )
                        .await?,
                ))))
            }
        }
    }
}

#[async_trait]
impl FileReadSdk for ServerSdk {
    #[cfg_attr(test, mutants::skip)]
    async fn read(&self, call: &ReadCall) -> Result<Option<FileReply>, FileReadFailure> {
        let operation = match call.operation {
            Operation::Retrieve => ReadOperation::Retrieve {
                file_id: &call.file_id,
            },
            Operation::List => ReadOperation::List {
                purpose: call.purpose.as_deref(),
            },
        };
        let context = ReadContext {
            trusted: call.trusted.as_ref(),
            client: None,
            logger: None,
        };
        let answer = self
            .reads
            .run(ReadEntry::Async, operation, &call.kwargs, context)
            .await
            .map_err(dispatch_error)?;
        Ok(Some(FileReply {
            answer,
            hidden: JsonMap::new(),
        }))
    }
}

fn dispatch_error(error: FileReadError<ServerReadError>) -> FileReadFailure {
    match error {
        FileReadError::Timeout(timeout) => FileReadFailure::Raised(timeout.to_string()),
        FileReadError::Secret(secret) => FileReadFailure::Raised(secret.to_string()),
        FileReadError::UnknownProvider { name, .. } => {
            FileReadFailure::Raised(format!("'{name}' is not a valid LlmProviders"))
        }
        FileReadError::Unsupported { provider, function } => errors::http(
            400,
            &format!(
                "LiteLLM doesn't support {provider} for '{}'. Only 'openai', 'azure', 'manus', and 'anthropic' are supported.",
                function.name()
            ),
        ),
        FileReadError::Dispatch(ServerReadError::Files(file_error)) => {
            errors::files_error(&file_error)
        }
        FileReadError::Dispatch(ServerReadError::Vertex(vertex)) => {
            errors::files_error(&FilesError::from(vertex))
        }
        FileReadError::Dispatch(ServerReadError::Unbuilt { config }) => FileReadFailure::Raised(
            format!("the {config} file call is not implemented in this build"),
        ),
        FileReadError::Dispatch(ServerReadError::Catalog(exception)) => {
            FileReadFailure::Proxy(exception)
        }
    }
}

pub(super) struct NoHooks;

#[async_trait]
impl FileReadHooks for NoHooks {
    #[cfg_attr(test, mutants::skip)]
    async fn success(
        &self,
        _data: &mut JsonMap,
        _response: &ListedResponse,
    ) -> Result<Option<ListedResponse>, FileReadFailure> {
        Ok(None)
    }

    #[cfg_attr(test, mutants::skip)]
    async fn failure(&self, _data: &JsonMap, _error: &FileReadFailure) {}

    #[cfg_attr(test, mutants::skip)]
    fn success_status(&self, _call_id: &str) {}
}
