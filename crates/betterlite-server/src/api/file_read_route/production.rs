use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::types::Config;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::file_provider_read::FileProviderRead;
use betterlite_core::api::file_provider_read::error::FileReadError;
use betterlite_core::api::file_provider_read::target::{
    FileListing, FileReadDispatch, ReadAnswer, ReadOperation, ReadTarget,
};
use betterlite_core::api::file_provider_read::{ReadContext, ReadEntry};
use betterlite_core::api::file_read_route::ListedResponse;
use betterlite_core::api::resource_sdk_settings::timeout::FineTuningTimeout;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::files::error::FilesError;
use betterlite_openai::files::records::FileQuery;
use betterlite_openai::files::{ClientArgs, FilesApi, get_openai_client, select_client};
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_provider::api::file_provider_selection::{
    FileProviderConfig, file_config_selection,
};
use chrono::Utc;
use thiserror::Error;
use uuid::Uuid;

use self::catalog::{ConfigCatalog, ConfigGrants};
use super::errors;
use super::ports::{
    FileReadFailure, FileReadHooks, FileReadSdk, FileReadState, FileReply, Operation, ReadCall,
    ReadKey,
};
use crate::pre_call_step::{PreCallSettings, PreCallStep};
use crate::state::Shared;

pub(crate) mod catalog;

pub(crate) type ProductionState = FileReadState<ConfigCatalog, ConfigGrants>;

#[cfg_attr(test, mutants::skip)]
pub(crate) fn state(config: &Config, shared: &Shared) -> ProductionState {
    // LiteLLM leaves llm_router None when the model list is empty, and every router-based branch answers for that
    let catalog = (!config.model_list.is_empty()).then(|| {
        Arc::new(ConfigCatalog {
            config: config.clone(),
        })
    });
    FileReadState {
        pre_call: Arc::new(PreCallStep::<ReadKey>::standalone(
            PreCallSettings::default(),
        )),
        sdk: Arc::new(ServerSdk {
            reads: FileProviderRead {
                dispatch: ServerReadDispatch {
                    files: FilesApi {
                        transport: shared.client.clone(),
                        boundaries: Uuid::new_v4,
                    },
                },
                settings: config.sections.resource_sdk_settings.clone(),
                clock: || Utc::now().fixed_offset(),
                call_ids: Uuid::new_v4,
            },
        }),
        catalog,
        grants: Arc::new(ConfigGrants),
        hooks: Arc::new(NoHooks),
        managed_files: None,
        require_managed_files: config.sections.file_upload_options.require_managed_files,
        request_body: config.sections.request_body,
        limits: ApiLimits::default(),
        detailed_timing: config.sections.detailed_timing,
        version: String::from(env!("CARGO_PKG_VERSION")),
    }
}

pub(super) struct ServerSdk {
    reads: FileProviderRead<ServerReadDispatch>,
}

#[derive(Debug, Error)]
enum ServerReadError {
    #[error(transparent)]
    Files(#[from] FilesError),
    #[error("the {config} file call is not implemented in this build")]
    Unbuilt { config: &'static str },
}

struct ServerReadDispatch {
    files: FilesApi<betterlite_http::proxy::ProxiedClient>,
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
            ReadTarget::Compatible(read) => {
                let client = select_client(
                    get_openai_client(
                        ClientArgs {
                            api_key: read.api_key.clone(),
                            api_base: Some(read.api_base),
                            timeout: match read.mode.timeout {
                                FineTuningTimeout::Seconds(seconds) => {
                                    std::time::Duration::try_from_secs_f64(seconds).ok()
                                }
                                FineTuningTimeout::Structured(phases) => phases
                                    .read
                                    .or(phases.connect)
                                    .or(phases.write)
                                    .or(phases.pool)
                                    .and_then(|seconds| {
                                        std::time::Duration::try_from_secs_f64(seconds).ok()
                                    }),
                            },
                            max_retries: read
                                .max_retries
                                .and_then(|count| u32::try_from(count).ok()),
                            organization: read.organization,
                        },
                        None,
                        read.mode.is_async,
                    )?,
                    read.mode.is_async,
                )?;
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
            ReadTarget::Azure(_) => Err(ServerReadError::Unbuilt { config: "azure" }),
            ReadTarget::Generic(read) => Err(ServerReadError::Unbuilt {
                config: read.config.class_name(),
            }),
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
            .map_err(|error| match error {
                FileReadError::Timeout(timeout) => FileReadFailure::Raised(timeout.to_string()),
                FileReadError::UnknownProvider { name, .. } => FileReadFailure::Raised(format!(
                    "'{name}' is not a valid LlmProviders"
                )),
                FileReadError::Unsupported { provider, function } => errors::http(
                    400,
                    &format!(
                        "LiteLLM doesn't support {provider} for '{}'. Only 'openai', 'azure', 'manus', and 'anthropic' are supported.",
                        function.name()
                    ),
                ),
                FileReadError::Dispatch(ServerReadError::Files(error)) => {
                    errors::files_error(&error)
                }
                FileReadError::Dispatch(ServerReadError::Unbuilt { config }) => {
                    FileReadFailure::Raised(format!(
                        "the {config} file call is not implemented in this build"
                    ))
                }
            })?;
        Ok(Some(FileReply {
            answer,
            hidden: JsonMap::new(),
        }))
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
