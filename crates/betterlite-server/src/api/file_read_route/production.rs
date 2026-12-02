use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_auth::auth_model_patterns::pattern::UnresolvedProviderInference;
use betterlite_auth::auth_request_models::RequestedModels;
use betterlite_auth::entity_model_access::error::EntityModelAccessError;
use betterlite_auth::entity_model_access::resolved::{ResolvedDeps, can_key_call_resolved_model};
use betterlite_azure::azure_files::client::{
    ClientMaterializer, ClientSettings, Connection, Opened, SelectedClient,
};
use betterlite_azure::azure_files::error::AzureFilesError;
use betterlite_azure::azure_files::{Operation as AzureOperation, Reply as AzureReply, call};
use betterlite_azure::azure_urls::AuthParams;
use betterlite_azure::credentials::cache::RefreshProviderCache;
use betterlite_azure::endpoints::get_client::ClientCache;
use betterlite_azure::endpoints::projection::{
    ClientIdentity, ClientKind as AzureClientKind, ClientOutcome, LiteLlmParams, SessionKind,
};
use betterlite_config::sections::azure_endpoints::Settings as EndpointSettings;
use betterlite_config::sections::resource_sdk_settings::Settings;
use betterlite_config::types::{Config, ModelDeployment};
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::assistant_read_delete::sdk_dispatch::NoSources;
use betterlite_core::api::file_credentials::catalog::{CredentialCatalog, DeploymentRow};
use betterlite_core::api::file_credentials::routing::{GrantRequest, ModelGrant};
use betterlite_core::api::file_provider_read::error::FileReadError;
use betterlite_core::api::file_provider_read::target::{
    AzureRead, CompatibleRead, FileListing, FileReadDispatch, ReadAnswer, ReadOperation, ReadTarget,
};
use betterlite_core::api::file_provider_read::{FileProviderRead, ReadContext, ReadEntry};
use betterlite_core::api::file_read_route::ListedResponse;
use betterlite_core::api::model_credentials::CredentialSource;
use betterlite_core::api::resource_sdk_settings::timeout::{FineTuningTimeout, StructuredTimeout};
use betterlite_error::proxy_exception::ProxyException;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::decisions::Json;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::files::error::FilesError;
use betterlite_openai::files::records::{FileObject, FilePage, FileQuery};
use betterlite_openai::files::{
    ClientArgs, FilesApi, FilesClient, get_openai_client, select_client,
};
use betterlite_provider::api::file_provider_selection::{
    FileProviderConfig, file_config_selection,
};
use secrecy::ExposeSecret as _;
use uuid::Uuid;

use super::errors;
use super::ports::{
    FileReadFailure, FileReadHooks, FileReadSdk, FileReadState, FileReply, Operation, ReadCall,
    ReadKey,
};
use crate::pre_call_step::{PreCallSettings, PreCallStep};
use crate::state::Shared;

// The router's model list as the file credential helpers read it: deployment id first, then model_name
pub(super) struct ConfigCatalog {
    config: Config,
}

impl ConfigCatalog {
    fn deployment(&self, model_id: &str) -> Option<&ModelDeployment> {
        self.config
            .model_list
            .iter()
            .find(|deployment| deployment.model_info.id.as_deref() == Some(model_id))
            .or_else(|| {
                self.config
                    .model_list
                    .iter()
                    .find(|deployment| deployment.model_name == model_id)
            })
    }
}

fn model_info(deployment: &ModelDeployment) -> JsonObject {
    deployment
        .model_info
        .id
        .as_ref()
        .map(|id| {
            let mut info = JsonObject::new();
            info.insert(String::from("id"), Json::Text(id.clone()));
            info
        })
        .unwrap_or_default()
}

// get_deployment_credentials_with_provider: litellm_params, then model, then the provider from its prefix
fn credentials(deployment: &ModelDeployment) -> JsonObject {
    let params = &deployment.litellm_params;
    let model = params
        .model
        .clone()
        .unwrap_or_else(|| deployment.model_name.clone());
    let mut fields = JsonObject::new();
    if let Some(key) = &params.api_key {
        fields.insert(
            String::from("api_key"),
            Json::Text(key.expose_secret().to_owned()),
        );
    }
    if let Some(base) = &params.api_base {
        fields.insert(String::from("api_base"), Json::Text(base.clone()));
    }
    if let Some(version) = &params.api_version {
        fields.insert(String::from("api_version"), Json::Text(version.clone()));
    }
    let provider = model.split_once('/').map_or("openai", |(prefix, _)| prefix);
    fields.insert(
        String::from("custom_llm_provider"),
        Json::Text(provider.to_owned()),
    );
    fields.insert(String::from("model"), Json::Text(model));
    fields
}

impl CredentialSource for ConfigCatalog {
    type Error = Infallible;

    fn credentials_with_provider(
        &self,
        model_id: &str,
        _team_id: Option<&str>,
    ) -> Result<Option<JsonObject>, Infallible> {
        Ok(self.deployment(model_id).map(credentials))
    }
}

impl CredentialCatalog for ConfigCatalog {
    fn model_names(&self, _team_id: Option<&str>) -> Result<Vec<String>, Infallible> {
        Ok(self
            .config
            .model_list
            .iter()
            .map(|deployment| deployment.model_name.clone())
            .collect())
    }

    fn model_access_groups(&self) -> Result<indexmap::IndexMap<String, Vec<String>>, Infallible> {
        Ok(indexmap::IndexMap::new())
    }

    fn deployments(&self) -> Result<Vec<DeploymentRow>, Infallible> {
        Ok(self
            .config
            .model_list
            .iter()
            .map(|deployment| DeploymentRow {
                model_name: deployment.model_name.clone(),
                model_info: model_info(deployment),
            })
            .collect())
    }

    fn resolved_model_info(&self, model_id: &str) -> Result<Option<JsonObject>, Infallible> {
        Ok(self.deployment(model_id).map(model_info))
    }
}

// authorize_model_for_key with the reads the files routes leave unset
pub(super) struct ConfigGrants;

#[async_trait]
impl ModelGrant<ConfigCatalog> for ConfigGrants {
    type Error = ProxyException;

    async fn authorize(
        &self,
        request: &GrantRequest<'_, ConfigCatalog>,
    ) -> Result<(), ProxyException> {
        let Some(token) = request.principal.source_key.0.as_ref() else {
            return Ok(());
        };
        let aliases = BTreeMap::new();
        let context = betterlite_auth::auth_model_patterns::decision::ModelAccessContext {
            view: None,
            global_model_aliases: &aliases,
            compaction: None,
            provider: &UnresolvedProviderInference,
            max_recurse_depth: 0,
        };
        let deps = ResolvedDeps {
            teams: None,
            projects: None,
            admission: None,
            now: 0.0,
        };
        can_key_call_resolved_model(
            &RequestedModels::One(request.model.to_owned()),
            token,
            &context,
            &deps,
        )
        .await
        .map_err(|error| match error {
            EntityModelAccessError::Denied(denial) => denial.as_proxy_exception().clone(),
            other => betterlite_auth::auth_errors::conversion::other_message_exception(
                &other.to_string(),
            ),
        })
    }
}

#[derive(Debug, thiserror::Error)]
enum DispatchError {
    #[error(transparent)]
    Files(#[from] FilesError),
    #[error(transparent)]
    Azure(#[from] AzureFilesError),
    #[error("the {config} file call is not implemented in this build")]
    Unbuilt { config: &'static str },
    #[error("the file call answered with another reply kind")]
    Reply,
}

struct ServerDispatch {
    openai: FilesApi<ProxiedClient>,
    client: ProxiedClient,
    environment: BTreeMap<String, String>,
    endpoints: EndpointSettings,
}

impl FileReadDispatch for ServerDispatch {
    type Config = FileProviderConfig;
    type Client = ();
    type Error = DispatchError;

    fn files_config(&self, provider: ProviderId) -> Option<FileProviderConfig> {
        file_config_selection("", provider)
    }

    async fn read(
        &self,
        target: ReadTarget<'_, FileProviderConfig, ()>,
        operation: ReadOperation<'_>,
    ) -> Result<ReadAnswer, DispatchError> {
        match target {
            ReadTarget::Compatible(read) => {
                Ok(compatible_answer(&self.openai, &read, operation).await?)
            }
            ReadTarget::Azure(read) => azure_answer(self, &read, operation).await,
            ReadTarget::Generic(read) => Err(DispatchError::Unbuilt {
                config: read.config.class_name(),
            }),
        }
    }
}

async fn compatible_answer(
    openai: &FilesApi<ProxiedClient>,
    read: &CompatibleRead,
    operation: ReadOperation<'_>,
) -> Result<ReadAnswer, FilesError> {
    let client = openai_client(read)?;
    match operation {
        ReadOperation::Retrieve { file_id } => Ok(ReadAnswer::File(Box::new(
            openai.retrieve_file(&client, file_id).await?,
        ))),
        ReadOperation::List { purpose } => {
            let query = FileQuery {
                purpose: purpose.map(str::to_owned),
            };
            Ok(ReadAnswer::Listing(FileListing::Page(Box::new(
                openai.list_files(&client, &query).await?,
            ))))
        }
    }
}

fn openai_client(read: &CompatibleRead) -> Result<FilesClient, FilesError> {
    let args = ClientArgs {
        api_key: read.api_key.clone(),
        api_base: Some(read.api_base.clone()),
        timeout: deadline(read.mode.timeout),
        max_retries: read.max_retries.and_then(|count| u32::try_from(count).ok()),
        organization: read.organization.clone(),
    };
    select_client(
        get_openai_client(args, None, read.mode.is_async)?,
        read.mode.is_async,
    )
}

async fn azure_answer(
    dispatch: &ServerDispatch,
    read: &AzureRead,
    operation: ReadOperation<'_>,
) -> Result<ReadAnswer, DispatchError> {
    let opened = open_azure(
        dispatch,
        ClientSettings {
            api_key: read.api_key.clone(),
            api_base: read.api_base.clone(),
            api_version: read.api_version.clone(),
        },
        read.mode.is_async,
        LiteLlmParams {
            azure_ad_token: None,
            auth: AuthParams::default(),
            max_retries: read.max_retries,
            timeout: Some(seconds_of(read.mode.timeout)),
        },
    )?;
    let asked = match operation {
        ReadOperation::Retrieve { file_id } => AzureOperation::Retrieve(file_id),
        ReadOperation::List { purpose } => AzureOperation::List(purpose),
    };
    match call(&opened, &dispatch.client, asked).await? {
        AzureReply::Object(object) => file_answer(operation, object),
        AzureReply::Page(page) => page_answer(operation, page),
        AzureReply::Content(_) | AzureReply::Deleted(_) => Err(DispatchError::Reply),
    }
}

fn file_answer(
    operation: ReadOperation<'_>,
    object: FileObject,
) -> Result<ReadAnswer, DispatchError> {
    match operation {
        ReadOperation::Retrieve { .. } => Ok(ReadAnswer::File(Box::new(object))),
        ReadOperation::List { .. } => Err(DispatchError::Reply),
    }
}

fn page_answer(operation: ReadOperation<'_>, page: FilePage) -> Result<ReadAnswer, DispatchError> {
    match operation {
        ReadOperation::List { .. } => Ok(ReadAnswer::Listing(FileListing::Page(Box::new(page)))),
        ReadOperation::Retrieve { .. } => Err(DispatchError::Reply),
    }
}

fn open_azure(
    dispatch: &ServerDispatch,
    settings: ClientSettings,
    is_async: bool,
    params: LiteLlmParams,
) -> Result<Opened, AzureFilesError> {
    let sources = NoSources;
    let materializer = NoMaterializer;
    let mut cache = NoCache;
    let mut refresh = RefreshProviderCache::new(&sources);
    Connection {
        settings,
        params,
        provider: None,
        supplied: None,
        is_async,
        endpoints: &dispatch.endpoints,
        environment: &dispatch.environment,
        sources: &sources,
        session: SessionKind::Dedicated,
        refresh_enabled: false,
        cache: &mut cache,
        refresh: &mut refresh,
        materializer: &materializer,
    }
    .open()
}

struct NoCache;

impl ClientCache for NoCache {
    fn get(&self, _identity: &ClientIdentity) -> Option<AzureClientKind> {
        None
    }

    fn set(&mut self, _identity: ClientIdentity, _kind: AzureClientKind, _owned: bool) {}
}

struct NoMaterializer;

impl ClientMaterializer for NoMaterializer {
    fn materialize(
        &self,
        _outcome: &ClientOutcome<'_>,
    ) -> Result<Option<SelectedClient>, AzureFilesError> {
        Ok(None)
    }
}

fn phase_seconds(phases: StructuredTimeout) -> f64 {
    phases
        .read
        .or(phases.connect)
        .or(phases.write)
        .or(phases.pool)
        .unwrap_or(600.0_f64)
}

fn deadline(timeout: FineTuningTimeout) -> Option<Duration> {
    match timeout {
        FineTuningTimeout::Seconds(seconds) => Duration::try_from_secs_f64(seconds).ok(),
        FineTuningTimeout::Structured(phases) => {
            Duration::try_from_secs_f64(phase_seconds(phases)).ok()
        }
    }
}

fn seconds_of(timeout: FineTuningTimeout) -> f64 {
    match timeout {
        FineTuningTimeout::Seconds(seconds) => seconds,
        FineTuningTimeout::Structured(phases) => phase_seconds(phases),
    }
}

fn clock_now() -> chrono::DateTime<chrono::FixedOffset> {
    chrono::Utc::now().fixed_offset()
}

pub(super) struct ServerSdk {
    client: ProxiedClient,
    settings: Settings,
    environment: BTreeMap<String, String>,
    endpoints: EndpointSettings,
}

#[async_trait]
impl FileReadSdk for ServerSdk {
    async fn read(&self, call: &ReadCall) -> Result<Option<FileReply>, FileReadFailure> {
        let dispatch = ServerDispatch {
            openai: FilesApi {
                transport: self.client.clone(),
                boundaries: Uuid::new_v4,
            },
            client: self.client.clone(),
            environment: self.environment.clone(),
            endpoints: self.endpoints.clone(),
        };
        let service = FileProviderRead {
            dispatch,
            settings: self.settings.clone(),
            clock: clock_now,
            call_ids: Uuid::new_v4,
        };
        let operation = match call.operation {
            Operation::Retrieve => ReadOperation::Retrieve {
                file_id: call.file_id.as_str(),
            },
            Operation::List => ReadOperation::List {
                purpose: call.purpose.as_deref(),
            },
        };
        let context: ReadContext<'_, ()> = ReadContext {
            trusted: call.trusted.as_ref(),
            client: None,
            logger: None,
        };
        match service
            .run(ReadEntry::Async, operation, &call.kwargs, context)
            .await
        {
            Ok(answer) => Ok(Some(FileReply {
                answer,
                hidden: Default::default(),
            })),
            Err(error @ FileReadError::Unsupported { .. }) => Err(FileReadFailure::Http {
                status: 400,
                detail: error.to_string(),
            }),
            Err(FileReadError::Dispatch(DispatchError::Files(source))) => {
                Err(errors::files_error(&source))
            }
            Err(FileReadError::Dispatch(DispatchError::Azure(source))) => {
                Err(FileReadFailure::Raised(source.to_string()))
            }
            Err(FileReadError::Dispatch(source)) => {
                Err(FileReadFailure::Raised(source.to_string()))
            }
            Err(error @ (FileReadError::Timeout(_) | FileReadError::UnknownProvider { .. })) => {
                Err(FileReadFailure::Raised(error.to_string()))
            }
        }
    }
}

// the callback, alerting and status hooks belong to B8393, B8394 and B8395
pub(super) struct NoHooks;

#[async_trait]
impl FileReadHooks for NoHooks {
    async fn success(
        &self,
        _data: &mut betterlite_openai::openai_base_config::Object,
        _response: &ListedResponse,
    ) -> Result<Option<ListedResponse>, FileReadFailure> {
        Ok(None)
    }

    async fn failure(
        &self,
        _data: &betterlite_openai::openai_base_config::Object,
        _error: &FileReadFailure,
    ) {
    }

    fn success_status(&self, _call_id: &str) {}
}

pub(super) type ProductionState = FileReadState<ConfigCatalog, ConfigGrants>;

pub(super) fn state(config: &Config, shared: &Shared) -> ProductionState {
    let environment = config
        .environment_variables
        .iter()
        .filter_map(|(name, value)| {
            let secret = value.as_ref()?;
            Some((name.clone(), secret.expose_secret().to_owned()))
        })
        .collect();
    FileReadState {
        pre_call: Arc::new(PreCallStep::<ReadKey>::standalone(
            PreCallSettings::default(),
        )),
        sdk: Arc::new(ServerSdk {
            client: shared.client.clone(),
            settings: config.sections.resource_sdk_settings.clone(),
            environment,
            endpoints: config.sections.azure_endpoints.clone(),
        }),
        catalog: Some(Arc::new(ConfigCatalog {
            config: config.clone(),
        })),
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
