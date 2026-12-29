use self::resources::Resource;
use super::native::{NativeFiles, Runtime};
use super::{DeleteState, Failure, Fields, ServerState, envelope, refused};
use betterlite_core::api::file_content_route::status_error_envelope;
use betterlite_core::api::file_provider_write::{
    ConfigDelete, DeleteInput, DeleteTarget, FileWriteError, FileWriteProviders, ProviderCall,
    UploadTarget, WriteParams, service::FileWrite,
};
use betterlite_core::api::file_upload_routing::route::apply_kwargs;
use betterlite_core::api::resource_sdk_settings::ResourceSdkSettings;
use betterlite_core::api::resource_sdk_settings::timeout::FineTuningTimeout;
use betterlite_core::api::{batch_create_route::text_of, managed_file_routes::Target};
use betterlite_http::client_kind::ClientKind;
use betterlite_models::{identity::provider_id::ProviderId, resolution::CatalogTables};
use betterlite_openai::files::records::{FileDeleted, FileObject};
use betterlite_openai::files::{self, ClientArgs, FilesApi, error::FilesError};
use betterlite_provider::api::file_provider_selection::{self, FileProviderConfig};
use betterlite_vertex::studio_files::RequestParams;
use std::{future::ready, sync::Arc, time::Duration};

mod anthropic;
pub(crate) mod azure;
mod cloud;
mod resources;
mod tests;

struct Providers<'state>(&'state DeleteState, Runtime);

pub(super) async fn execute(
    state: &DeleteState,
    runtime: Runtime,
    target: Target,
    data: &Fields,
) -> Result<FileDeleted, Failure> {
    let server = &state.server;
    let shared = &server.shared;
    let tables = CatalogTables::new(Arc::clone(&shared.model_cost));
    let snapshot = tables.model_cost.load();
    let service = FileWrite {
        providers: Providers(state, runtime),
        settings: ResourceSdkSettings::from(&server.config.sections.resource_sdk_settings),
        resolution: &tables.context(&snapshot),
        clock: runtime.clock,
        call_ids: runtime.id,
        secrets: shared.live_secrets.clone(),
    };
    let request = input(target, data);
    let mode = ClientKind::Asynchronous;
    let result = service.delete_file(mode, &request).await;
    result.map_err(|error| match error {
        FileWriteError::Provider(failure) => failure,
        other @ (FileWriteError::LoggingObjectRequired
        | FileWriteError::Passthrough { .. }
        | FileWriteError::TimeoutText { .. }
        | FileWriteError::Timeout(_)
        | FileWriteError::UnknownProvider { .. }
        | FileWriteError::UnsupportedUpload { .. }
        | FileWriteError::UnsupportedDelete { .. }
        | FileWriteError::Secret(_)) => {
            let status = if other.bad_request().is_some() {
                400
            } else {
                500
            };
            refused(status, &other)
        }
    })
}

fn input(target: Target, data: &Fields) -> DeleteInput<(), ()> {
    let mut params = WriteParams {
        api_base: None,
        api_key: None,
        api_version: None,
        organization: None,
        timeout: None,
        request_timeout: None,
        max_retries: None,
        passthrough: None,
        litellm_call_id: text_of(data, "litellm_call_id").map(Some),
        id: text_of(data, "id"),
        logger: Some(()),
        client: None,
        credentials: target.trusted,
    };
    apply_kwargs(&mut params, data);
    if let Some(trusted) = &params.credentials {
        params.api_key = trusted.values.get("api_key").cloned().or(params.api_key);
    }
    DeleteInput {
        file_id: target.file_id,
        custom_llm_provider: Some(target.provider),
        model: text_of(data, "model"),
        extra_headers: None,
        extra_body: None,
        params,
    }
}

impl FileWriteProviders for Providers<'_> {
    type Logger = ();
    type Client = ();
    type Config = FileProviderConfig;
    type Error = Failure;
    fn files_config(&self, provider: ProviderId) -> Option<FileProviderConfig> {
        file_provider_selection::file_config_selection("", provider)
    }
    fn upload(
        &self,
        _target: UploadTarget<'_, Self>,
    ) -> impl Future<Output = Result<FileObject, Failure>> + Send {
        ready(Err(refused(500, &"the delete route cannot upload files")))
    }
    async fn delete(&self, target: DeleteTarget<'_, Self>) -> Result<FileDeleted, Failure> {
        use DeleteTarget::{Azure, Config, OpenAi};
        match target {
            OpenAi { call, file_id } => self.openai(call, file_id).await.map_err(files_error),
            Azure {
                call,
                file_id,
                params,
                ..
            } => azure::delete(self.0, call, file_id, params).await,
            Config(call) => self.configured(call).await,
        }
    }
}

impl Providers<'_> {
    async fn configured(&self, call: ConfigDelete<'_, Self>) -> Result<FileDeleted, Failure> {
        use FileProviderConfig::{GoogleAiStudio, Mistral, Xai};
        let resource = Resource::for_delete(&self.0.server, self.1.now, &call)?;
        match call.config {
            GoogleAiStudio | Mistral | Xai => {
                let api_base = call.params.api_base.map(str::to_owned);
                let api_key = call.params.api_key.cloned();
                let files = NativeFiles {
                    runtime: self.1,
                    config: &self.0.server.config,
                    client: &self.0.server.shared.client,
                    provider: call.config,
                    params: RequestParams { api_key, api_base },
                    timeout: call.timeout,
                };
                let result = files.delete(call.file_id).await;
                result.map_err(FilesError::from).map_err(files_error)
            }
            FileProviderConfig::VertexAi => cloud::vertex(&resource).await,
            FileProviderConfig::Bedrock => cloud::bedrock(&resource).await,
            FileProviderConfig::Anthropic => {
                anthropic::delete(&resource, self.1.unix_seconds).await
            }
            FileProviderConfig::Manus => resource.manus().await,
        }
    }

    async fn openai(&self, call: ProviderCall, id: &str) -> Result<FileDeleted, FilesError> {
        let seconds = match call.timeout {
            FineTuningTimeout::Seconds(value) => Some(value),
            FineTuningTimeout::Structured(parts) => {
                parts.read.or(parts.connect).or(parts.write).or(parts.pool)
            }
        };
        let args = ClientArgs {
            api_key: call.api_key,
            api_base: call.api_base,
            organization: call.organization,
            timeout: seconds.and_then(|value| Duration::try_from_secs_f64(value).ok()),
            max_retries: call.max_retries.and_then(|count| u32::try_from(count).ok()),
        };
        let client = files::select_client(files::get_openai_client(args, None, true)?, true)?;
        let api = FilesApi {
            transport: self.0.server.shared.client.clone(),
            boundaries: self.1.id,
        };
        api.delete_file(&client, id).await
    }
}

fn files_error(error: FilesError) -> Failure {
    match error {
        FilesError::Status(status) => envelope(status_error_envelope(&status)),
        other @ (FilesError::NotInitialized
        | FilesError::NotAsync
        | FilesError::EmptyValue { .. }
        | FilesError::DotSegment { .. }
        | FilesError::BaseUrl { .. }
        | FilesError::Header { .. }
        | FilesError::Decode { .. }
        | FilesError::Transport { .. }
        | FilesError::Body { .. }) => refused(500, &other),
    }
}
