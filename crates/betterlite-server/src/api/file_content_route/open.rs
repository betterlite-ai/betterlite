use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_azure::azure_files::error::AzureFilesError;
use betterlite_config::sections::resource_sdk_settings::Settings as ResourceSettings;
use betterlite_core::api::file_content_stream::error::FileContentError;
use betterlite_core::api::file_content_stream::target::{CallerClient, FileContentDispatch};
use betterlite_core::api::file_content_stream::{
    ContentCall, ContentContext, ContentEntry, ContentKwargs, FileContentStream,
};
use betterlite_http::client_kind::{ClientKind, SuppliedClient};
use betterlite_logging::gcs_logger::auth::GoogleCloudAuth;
use betterlite_models::controls::call_params::TrustedCredentials;
use betterlite_models::decisions::Json;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;
use betterlite_models::source::{CatalogSnapshot, CatalogStore};
use betterlite_openai::files::FilesApi;
use betterlite_openai::files::error::{FilesError, StatusError};
use betterlite_provider::vertex_service_dispatch::download::{Download, DownloadError};
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use chrono::Utc;
use secrecy::SecretString;
use serde::de::DeserializeOwned;

use super::catalog::resolve_call;
use super::dispatch::ContentDispatch;
pub(crate) use super::dispatch::{DispatchError, SilentLogging};
use super::ports::{ContentOpener, OpenCall, OpenFailure, OpenedContent};
use crate::server::chat_setup::vertex_embedding::vertex_credential_cache;
use crate::state::ServerState;
use crate::state::shared::Shared;

pub(super) mod environment;
mod opened;

use self::environment::{environment_variables, resource_settings};
use self::opened::opened;

pub(in crate::api) struct NoCache;
pub(in crate::api) struct NoMaterializer;

pub(crate) type OpenResult = Result<OpenedContent, OpenFailure>;

pub(crate) struct ProductionOpener {
    shared: Arc<Shared>,
    environment: BTreeMap<String, String>,
    settings: ResourceSettings,
    // each open resolves the provider over the map this store holds when the call starts
    pub(super) model_cost: Arc<CatalogStore>,
    api_key: Option<SecretString>,
    api_base: Option<String>,
    download: Download,
    secrets: LiveSecrets,
}

impl ProductionOpener {
    pub(crate) fn new(state: &Arc<ServerState>) -> Self {
        let settings = resource_settings(&state.config);
        Self {
            environment: environment_variables(state),
            api_key: settings.api_key.clone(),
            api_base: settings.api_base.clone(),
            shared: Arc::clone(&state.shared),
            download: Download {
                config: Arc::new(state.config.clone()),
                client: state.shared.client.clone(),
                environment: Arc::new(state.shared.environment.clone()),
                credentials: Arc::new(vertex_credential_cache(state)),
                buffered_auth: GoogleCloudAuth::default(),
                clock: state.executor.clock,
                next_id: state.executor.next_id,
            },
            settings,
            model_cost: Arc::clone(&state.shared.model_cost),
            secrets: state.shared.live_secrets.clone(),
        }
    }

    pub(super) fn resolution<'deps>(
        &'deps self,
        snapshot: &'deps CatalogSnapshot,
        known_models: &'deps BTreeSet<String>,
        custom_providers: &'deps BTreeSet<String>,
    ) -> ResolutionContext<'deps> {
        ResolutionContext {
            catalog: snapshot.catalog.as_ref(),
            known_model_names: known_models,
            custom_providers,
            environment: &self.environment,
            registry: JSONProviderRegistry::load(),
            policies: ProviderPolicies::default(),
            globals: GlobalCredentials {
                api_key: self.api_key.clone(),
                api_base: self.api_base.clone(),
                xai_key: None,
                inception_key: None,
                lemonade_key: None,
            },
        }
    }

    fn dispatch(&self) -> ContentDispatch {
        ContentDispatch {
            openai: FilesApi {
                transport: self.download.client.clone(),
                boundaries: self.download.next_id,
            },
            client: self.download.client.clone(),
            environment: self.environment.clone(),
            config: Arc::clone(&self.download.config),
        }
    }
    pub(crate) async fn open_with<D>(&self, mut call: OpenCall, dispatch: D) -> OpenResult
    where
        D: FileContentDispatch<Client = Download, Logging = SilentLogging, Error = DispatchError>,
    {
        resolve_call(&self.shared, &mut call)?;
        let known_models = BTreeSet::new();
        let custom_providers = BTreeSet::new();
        let model_cost = self.model_cost.load();
        let resolution = self.resolution(&model_cost, &known_models, &custom_providers);
        let sdk_kwargs = kwargs(&call.data, call.trusted.as_ref())
            .map_err(|error| OpenFailure::Kwargs(Box::new(error)))?;
        // afile_content(**data) applies data last, so a pre-call rewrite of the id wins over the route's own
        let provider = text(&call.data, "custom_llm_provider").unwrap_or(&call.provider);
        let content_call = ContentCall {
            file_id: text(&call.data, "file_id").unwrap_or(&call.file_id),
            model: text(&call.data, "model"),
            custom_llm_provider: Some(provider.to_owned()),
            extra_headers: text_map(&call.data, "extra_headers"),
            extra_body: text_map(&call.data, "extra_body"),
            chunk_size: 0,
            stream: stream(&call.data).unwrap_or(call.stream),
            kwargs: &sdk_kwargs,
        };
        let service = FileContentStream {
            dispatch,
            settings: self.settings.clone(),
            resolution: &resolution,
            clock: || Utc::now().fixed_offset(),
            call_ids: self.download.next_id,
            secrets: self.secrets.clone(),
        };
        let context = ContentContext {
            trusted: call.trusted.as_ref(),
            client: Some(CallerClient::Http(SuppliedClient {
                kind: ClientKind::Asynchronous,
                transport: &self.download,
            })),
            logger: None,
            logging: None,
        };
        service
            .run(ContentEntry::Async, &content_call, context)
            .await
            .map(|content| opened(&call.data, content))
            .map_err(failure)
    }
}
#[async_trait]
impl ContentOpener for ProductionOpener {
    async fn open(&self, call: OpenCall) -> Result<OpenedContent, OpenFailure> {
        self.open_with(call, self.dispatch()).await
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{1} is not the type its field declares: {0}")]
pub(crate) struct KwargsError(#[source] serde_json::Error, &'static str);

pub(super) fn kwargs(
    data: &JsonObject,
    trusted: Option<&TrustedCredentials>,
) -> Result<ContentKwargs, KwargsError> {
    Ok(ContentKwargs {
        api_key: trusted
            .and_then(|snapshot| snapshot.values.get("api_key").cloned())
            .or_else(|| text(data, "api_key").map(|key| SecretString::from(key.to_owned()))),
        api_base: text(data, "api_base").map(str::to_owned),
        api_version: text(data, "api_version").map(str::to_owned),
        organization: text(data, "organization").map(str::to_owned),
        timeout: timeout(data, "timeout")?,
        request_timeout: timeout(data, "request_timeout")?,
        max_retries: integer(data, "max_retries"),
        litellm_call_id: text(data, "litellm_call_id").map(str::to_owned),
        id: text(data, "id").map(str::to_owned),
    })
}

fn timeout<T>(data: &JsonObject, field: &'static str) -> Result<Option<T>, KwargsError>
where
    T: DeserializeOwned,
{
    match data.get(field) {
        None | Some(Json::Null) => Ok(None),
        Some(value) => serde_json::to_value(value)
            .and_then(serde_json::from_value)
            .map(Some)
            .map_err(|source| KwargsError(source, field)),
    }
}

pub(super) fn stream(data: &JsonObject) -> Option<bool> {
    match data.get("stream")? {
        Json::Bool(value) => Some(*value),
        Json::Null | Json::Text(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => None,
    }
}

pub(super) fn failure(error: FileContentError<DispatchError>) -> OpenFailure {
    // a rejected provider is LiteLLM's BadRequestError, an HTTPException with the synthesized 400 response
    if error.bad_request().is_some() {
        return OpenFailure::Status(Box::new(StatusError {
            status: 400,
            message: error.to_string(),
            error_type: None,
            param: None,
            code: None,
        }));
    }
    match error {
        FileContentError::Dispatch(dispatch) => dispatch_failure(dispatch),
        FileContentError::Timeout(timeout) => OpenFailure::Failure(timeout.to_string()),
        FileContentError::UnknownProvider { provider } => {
            OpenFailure::Failure(format!("{provider} is not a valid LlmProviders"))
        }
        FileContentError::Unsupported { provider } => OpenFailure::Failure(format!(
            "LiteLLM doesn't support {provider} for 'file_content'. Supported providers are 'openai', 'azure', 'vertex_ai', 'bedrock', 'manus', 'anthropic'."
        )),
        FileContentError::UnsupportedStreaming { provider } => OpenFailure::Failure(format!(
            "LiteLLM doesn't support {provider} for streaming 'file_content'. Supported providers are ['hosted_vllm', 'litellm_proxy', 'openai', 'vertex_ai']."
        )),
        FileContentError::SyncVertexStreaming => OpenFailure::Failure(String::from(
            "Streaming 'file_content' for vertex_ai is only supported through 'afile_content'.",
        )),
        FileContentError::Reply => OpenFailure::Failure(String::from(
            "the file content dispatch answered with another reply kind",
        )),
        FileContentError::Secret(secret) => OpenFailure::Failure(secret.to_string()),
    }
}

fn dispatch_failure(error: DispatchError) -> OpenFailure {
    match error {
        DispatchError::Files(FilesError::Status(status))
        | DispatchError::Vertex(DownloadError::Files(FilesError::Status(status)))
        | DispatchError::Azure(AzureFilesError::Files {
            source: FilesError::Status(status),
        }) => OpenFailure::Status(status),
        DispatchError::Files(files) => OpenFailure::Failure(files.to_string()),
        DispatchError::Azure(azure) => OpenFailure::Failure(azure.to_string()),
        DispatchError::Vertex(vertex) => OpenFailure::Failure(vertex.to_string()),
        DispatchError::Unbuilt { config } => OpenFailure::Failure(format!(
            "the {config} file content call is not implemented in this build"
        )),
        DispatchError::Reply => OpenFailure::Failure(String::from(
            "the file content dispatch answered with another reply kind",
        )),
    }
}

pub(super) fn text<'object>(object: &'object JsonObject, field: &str) -> Option<&'object str> {
    match object.get(field)? {
        Json::Text(text) => Some(text),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => None,
    }
}

pub(super) fn integer(object: &JsonObject, field: &str) -> Option<i64> {
    match object.get(field)? {
        Json::Number(number) => number.as_i64(),
        Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_) => None,
    }
}

pub(super) fn text_map(object: &JsonObject, field: &str) -> Option<BTreeMap<String, String>> {
    let Json::Object(entries) = object.get(field)? else {
        return None;
    };
    Some(
        entries
            .iter()
            .filter_map(|(name, value)| match value {
                Json::Text(text) => Some((name.clone(), text.clone())),
                Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => {
                    None
                }
            })
            .collect(),
    )
}
