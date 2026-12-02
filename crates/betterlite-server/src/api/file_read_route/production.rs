use std::str::FromStr as _;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::types::Config;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::file_provider_read::ReadKwargs;
use betterlite_core::api::file_provider_read::target::{FileListing, ReadAnswer};
use betterlite_core::api::file_read_route::ListedResponse;
use betterlite_core::api::fine_tuning_read::{ReadTimeout, ReadTimeoutValue};
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::files::error::FilesError;
use betterlite_openai::files::records::FileQuery;
use betterlite_openai::files::{
    ClientArgs, FilesApi, FilesClient, get_openai_client, select_client,
};
use betterlite_openai::openai_base_config::Object as JsonMap;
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

const COMPATIBLE_PROVIDERS: [&str; 3] = ["openai", "hosted_vllm", "litellm_proxy"];
// LiteLLM's get_provider_files_config covers these; B1029 implements only the openai-compatible reads
const PROVIDER_CONFIG_PROVIDERS: [&str; 8] = [
    "azure",
    "bedrock",
    "gemini",
    "manus",
    "anthropic",
    "mistral",
    "vertex_ai",
    "xai",
];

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
            files: FilesApi {
                transport: shared.client.clone(),
                boundaries: Uuid::new_v4,
            },
            client: shared.client.clone(),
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
    files: FilesApi<ProxiedClient>,
    client: ProxiedClient,
}

#[async_trait]
impl FileReadSdk for ServerSdk {
    #[cfg_attr(test, mutants::skip)]
    async fn read(&self, call: &ReadCall) -> Result<Option<FileReply>, FileReadFailure> {
        let provider = call.kwargs.custom_llm_provider.0.as_str();
        if !COMPATIBLE_PROVIDERS.contains(&provider) {
            if PROVIDER_CONFIG_PROVIDERS.contains(&provider) {
                return Err(FileReadFailure::Raised(format!(
                    "{provider} file reads are not implemented in this build"
                )));
            }
            if ProviderId::from_str(provider).is_err() {
                return Err(FileReadFailure::Raised(format!(
                    "'{provider}' is not a valid LlmProviders"
                )));
            }
            let function = match call.operation {
                Operation::Retrieve => "file_retrieve",
                Operation::List => "file_list",
            };
            return Err(errors::http(
                400,
                &format!(
                    "LiteLLM doesn't support {provider} for '{function}'. Only 'openai', 'azure', 'manus', and 'anthropic' are supported."
                ),
            ));
        }
        let client = openai_client(call).map_err(|error| errors::files_error(&error))?;
        let answer = match call.operation {
            Operation::Retrieve => {
                let file = self
                    .files
                    .retrieve_file(&client, &call.file_id)
                    .await
                    .map_err(|error| errors::files_error(&error))?;
                ReadAnswer::File(Box::new(file))
            }
            Operation::List => {
                let query = FileQuery {
                    purpose: call.purpose.clone(),
                };
                let page = self
                    .files
                    .list_files(&client, &query)
                    .await
                    .map_err(|error| errors::files_error(&error))?;
                ReadAnswer::Listing(FileListing::Page(Box::new(page)))
            }
        };
        Ok(Some(FileReply {
            answer,
            hidden: JsonMap::new(),
        }))
    }
}

#[cfg_attr(test, mutants::skip)]
fn openai_client(call: &ReadCall) -> Result<FilesClient, FilesError> {
    let args = ClientArgs {
        api_key: call.kwargs.api_key.clone(),
        api_base: call.kwargs.api_base.clone(),
        timeout: deadline(&call.kwargs),
        max_retries: call
            .kwargs
            .max_retries
            .and_then(|count| u32::try_from(count).ok()),
        organization: call.kwargs.organization.clone(),
    };
    select_client(get_openai_client(args, None, false)?, false)
}

#[cfg_attr(test, mutants::skip)]
fn deadline(kwargs: &ReadKwargs) -> Option<Duration> {
    match kwargs.timeout.as_ref() {
        Some(ReadTimeout::Plain(value)) => plain_seconds(value),
        Some(ReadTimeout::Structured(_phases)) => None,
        None => kwargs.request_timeout.as_ref().and_then(plain_seconds),
    }
}

#[cfg_attr(test, mutants::skip)]
fn plain_seconds(value: &ReadTimeoutValue) -> Option<Duration> {
    let amount = match value {
        ReadTimeoutValue::Number(number) => number.as_f64()?,
        ReadTimeoutValue::Text(text) => text.parse::<f64>().ok()?,
    };
    Duration::try_from_secs_f64(amount).ok()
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
