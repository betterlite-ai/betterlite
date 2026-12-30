use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_azure::azure_files::client::{
    ClientMaterializer, ClientSettings, Connection, Opened, SelectedClient,
};
use betterlite_azure::azure_files::error::AzureFilesError;
use betterlite_azure::azure_files::{Operation as AzureOperation, Reply as AzureReply, call};
use betterlite_azure::credentials::cache::RefreshProviderCache;
use betterlite_azure::endpoints::get_client::ClientCache;
use betterlite_azure::endpoints::projection::{
    ClientIdentity, ClientKind, ClientOutcome, SessionKind,
};
use betterlite_config::types::Config;
use betterlite_core::api::assistant_read_delete::sdk_dispatch::NoSources;
use betterlite_core::api::file_content_stream::target::{
    AzureContent, CompatibleContent, ContentLogging, ContentOperation, ContentReply, ContentTarget,
    FileContentDispatch, NewLogger, StreamIdentity,
};
use betterlite_core::api::file_stream_logging::logging::{
    CallbackFailure, FailureCall, FileStreamLogger, SuccessCall,
};
use betterlite_core::api::resource_sdk_settings::timeout::FineTuningTimeout;
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::fields::payload::StandardLoggingPayload;
use betterlite_models::decisions::Json;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::files::error::FilesError;
use betterlite_openai::files::{
    ClientArgs, FilesApi, FilesClient, get_openai_client, select_client,
};
use betterlite_provider::api::file_provider_selection::{
    FileProviderConfig, file_config_selection,
};
use betterlite_provider::vertex_service_dispatch::download::{Download, DownloadError};
use chrono::{DateTime, FixedOffset};

use super::open::{NoCache, NoMaterializer};
use crate::api::managed_file_routes::native::{NativeFiles, SYSTEM, native_name};
use betterlite_vertex::studio_files::RequestParams;

#[derive(Debug, thiserror::Error)]
pub(crate) enum DispatchError {
    #[error(transparent)]
    Files(#[from] FilesError),
    #[error(transparent)]
    Azure(#[from] AzureFilesError),
    #[error(transparent)]
    Vertex(#[from] DownloadError),
    #[error("the {config} file content call is not implemented in this build")]
    Unbuilt { config: &'static str },
    #[error("the file content dispatch answered with another reply kind")]
    Reply,
}

pub(super) struct ContentDispatch {
    pub(super) openai: FilesApi<ProxiedClient>,
    pub(super) client: ProxiedClient,
    pub(super) environment: BTreeMap<String, String>,
    pub(super) config: Arc<Config>,
}

impl FileContentDispatch for ContentDispatch {
    type Config = FileProviderConfig;
    type Client = Download;
    type Logging = SilentLogging;
    type Error = DispatchError;

    // B2464's selection: every provider with a files config reaches the generic branch, as in the SDK bridge
    fn files_config(&self, provider: ProviderId) -> Option<Self::Config> {
        file_config_selection("", provider)
    }

    fn create_logging(&self, _seed: &NewLogger) -> Arc<Self::Logging> {
        Arc::new(SilentLogging)
    }

    async fn content(
        &self,
        target: ContentTarget<'_, Self::Config, Self::Client>,
        operation: ContentOperation<'_>,
    ) -> Result<ContentReply, DispatchError> {
        let connection = match target {
            ContentTarget::Compatible(content) => {
                OpenedClient::Compatible(Box::new(compatible_client(&content)?))
            }
            ContentTarget::Azure(content) => {
                OpenedClient::Azure(Box::new(open_azure(self, &content)?))
            }
            ContentTarget::Generic(content)
                if content.config == FileProviderConfig::VertexAi
                    && let Some(supplied) = content.client =>
            {
                return Ok(supplied.transport.read(&content, operation).await?);
            }
            ContentTarget::Generic(content) if native_name(content.config, true).is_some() => {
                let api_key = content.params.api_key;
                let api_base = content.params.api_base;
                let files = NativeFiles {
                    config: &self.config,
                    client: &self.client,
                    runtime: SYSTEM,
                    provider: content.config,
                    params: RequestParams { api_key, api_base },
                    timeout: content.mode.timeout,
                };
                return Ok(files.content(operation).await.map_err(FilesError::from)?);
            }
            ContentTarget::Generic(content) => {
                return Err(DispatchError::Unbuilt {
                    config: content.config.class_name(),
                });
            }
            ContentTarget::XaiBatch(_content) => {
                return Err(DispatchError::Unbuilt {
                    config: "xai batch results",
                });
            }
        };
        answer(self, connection, operation).await
    }
}

enum OpenedClient {
    Azure(Box<Opened>),
    Compatible(Box<FilesClient>),
}

async fn answer(
    dispatch: &ContentDispatch,
    connection: OpenedClient,
    operation: ContentOperation<'_>,
) -> Result<ContentReply, DispatchError> {
    match (connection, operation) {
        (OpenedClient::Compatible(client), ContentOperation::Buffered { request }) => dispatch
            .openai
            .file_content(&client, request)
            .await
            .map(|binary| ContentReply::Buffered(Box::new(binary)))
            .map_err(DispatchError::from),
        (
            OpenedClient::Compatible(client),
            ContentOperation::Streamed {
                request,
                chunk_size,
            },
        ) => dispatch
            .openai
            .file_content_streaming(&client, request, chunk_size)
            .await
            .map(|stream| ContentReply::Streamed(Box::new(stream)))
            .map_err(DispatchError::from),
        (OpenedClient::Azure(opened), ContentOperation::Buffered { request }) => {
            let AzureReply::Content(binary) =
                call(&opened, &dispatch.client, AzureOperation::Content(request)).await?
            else {
                return Err(DispatchError::Reply);
            };
            Ok(ContentReply::Buffered(Box::new(binary)))
        }
        // Azure is outside the streaming set, so the route never selects this operation.
        (OpenedClient::Azure(_), ContentOperation::Streamed { .. }) => Err(DispatchError::Reply),
    }
}

fn compatible_client(content: &CompatibleContent) -> Result<FilesClient, FilesError> {
    let args = ClientArgs {
        api_key: content.api_key.clone(),
        api_base: Some(content.api_base.clone()),
        timeout: deadline(content.mode.timeout),
        max_retries: content
            .max_retries
            .and_then(|retries| u32::try_from(retries).ok()),
        organization: content.organization.clone(),
    };
    select_client(
        get_openai_client(args, None, content.mode.is_async)?,
        content.mode.is_async,
    )
}

// read, connect, write, pool, then the SDK default
pub(super) fn deadline(timeout: FineTuningTimeout) -> Option<Duration> {
    match timeout {
        FineTuningTimeout::Seconds(seconds) => Duration::try_from_secs_f64(seconds).ok(),
        FineTuningTimeout::Structured(phases) => {
            let seconds = phases
                .read
                .or(phases.connect)
                .or(phases.write)
                .or(phases.pool)
                .unwrap_or(600.0_f64);
            Duration::try_from_secs_f64(seconds).ok()
        }
    }
}

fn open_azure(
    dispatch: &ContentDispatch,
    content: &AzureContent,
) -> Result<Opened, AzureFilesError> {
    let sources = NoSources;
    let materializer = NoMaterializer;
    let mut cache = NoCache;
    let mut refresh = RefreshProviderCache::new(&sources);
    Connection {
        settings: ClientSettings {
            api_key: content.api_key.clone(),
            api_base: content.api_base.clone(),
            api_version: content.api_version.clone(),
        },
        params: content.params.clone(),
        provider: None,
        supplied: None,
        is_async: content.mode.is_async,
        endpoints: &dispatch.config.sections.azure_endpoints,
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

impl ClientCache for NoCache {
    fn get(&self, _identity: &ClientIdentity) -> Option<ClientKind> {
        None
    }

    fn set(&mut self, _identity: ClientIdentity, _kind: ClientKind, _owned: bool) {}
}

impl ClientMaterializer for NoMaterializer {
    fn materialize(
        &self,
        _outcome: &ClientOutcome<'_>,
    ) -> Result<Option<SelectedClient>, AzureFilesError> {
        Ok(None)
    }
}

// B250 and B251 have no production bridge in this build, so a streamed file logs to nothing
pub(crate) struct SilentLogging;

impl ContentLogging for SilentLogging {
    fn record_identity(&self, _identity: &StreamIdentity<'_>) {}

    fn stream_logger(self: Arc<Self>) -> Arc<dyn FileStreamLogger> {
        self
    }
}

#[async_trait]
impl FileStreamLogger for SilentLogging {
    fn start_time(&self) -> Option<DateTime<FixedOffset>> {
        None
    }

    fn details_api_base(&self) -> Option<String> {
        None
    }

    fn build_payload(
        &self,
        _response: &Json,
        _start_time: DateTime<FixedOffset>,
        _end_time: DateTime<FixedOffset>,
    ) -> Option<StandardLoggingPayload> {
        None
    }

    fn success_handler(&self, _call: SuccessCall) -> Result<(), CallbackFailure> {
        Ok(())
    }

    async fn async_success_handler(&self, _call: SuccessCall) -> Result<(), CallbackFailure> {
        Ok(())
    }

    fn success_sync_callbacks(&self, _call: SuccessCall) -> Result<(), CallbackFailure> {
        Ok(())
    }

    fn failure_handler(&self, _call: FailureCall) -> Result<(), CallbackFailure> {
        Ok(())
    }

    async fn async_failure_handler(&self, _call: FailureCall) -> Result<(), CallbackFailure> {
        Ok(())
    }
}
