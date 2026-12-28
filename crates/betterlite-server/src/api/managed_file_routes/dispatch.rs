use std::future::ready;
use std::sync::Arc;
use std::time::Duration;

use betterlite_core::api::batch_create_route::text_of;
use betterlite_core::api::file_content_route::status_error_envelope;
use betterlite_core::api::file_provider_write::service::FileWrite;
use betterlite_core::api::file_provider_write::{
    ConfigDelete, DeleteInput, DeleteTarget, FileWriteError, FileWriteProviders, ProviderCall,
    UploadTarget, WriteParams,
};
use betterlite_core::api::file_upload_routing::route::apply_kwargs;
use betterlite_core::api::managed_file_routes::Target;
use betterlite_core::api::resource_sdk_settings::ResourceSdkSettings;
use betterlite_core::api::resource_sdk_settings::timeout::FineTuningTimeout;
use betterlite_http::client_kind::ClientKind;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::resolution::CatalogTables;
use betterlite_openai::files::error::FilesError;
use betterlite_openai::files::records::{FileDeleted, FileObject};
use betterlite_openai::files::{self, ClientArgs, FilesApi};
use betterlite_openai::openai_base_config::Object;
use betterlite_provider::api::file_provider_selection::{
    FileProviderConfig, file_config_selection,
};
use betterlite_provider::studio_dispatch::files::StudioFiles;
use betterlite_vertex::studio_files::RequestParams;
use chrono::Utc;
use uuid::Uuid;

use super::native::NativeFiles;
use super::reply::Deleted;
use super::{Failure, Fields, ServerState, envelope, refused};

mod anthropic;
mod azure;
mod cloud;
mod resources;
mod tests;

use self::resources::Resource;

struct Providers<'state>(&'state ServerState);

pub(super) async fn execute(
    server: &ServerState,
    target: Target,
    data: &Fields,
) -> Result<Deleted, Failure> {
    let shared = &server.shared;
    let tables = CatalogTables::new(Arc::clone(&shared.model_cost));
    let snapshot = tables.model_cost.load();
    let service = FileWrite {
        providers: Providers(server),
        settings: ResourceSdkSettings::from(&server.config.sections.resource_sdk_settings),
        resolution: &tables.context(&snapshot),
        clock: || Utc::now().fixed_offset(),
        call_ids: Uuid::new_v4,
        secrets: shared.live_secrets.clone(),
    };
    let request = input(target, data);
    let result = service
        .delete_file(ClientKind::Asynchronous, &request)
        .await;
    let file = result.map_err(|error| match error {
        FileWriteError::Provider(failure) => failure,
        other => match other.bad_request() {
            Some(_) => refused(400, &other),
            None => refused(500, &other),
        },
    })?;
    Ok(Deleted {
        file,
        hidden: Object::new(),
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
    if let Some(key) = params
        .credentials
        .as_ref()
        .and_then(|trusted| trusted.values.get("api_key"))
    {
        params.api_key = Some(key.clone());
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
        file_config_selection("", provider)
    }

    fn upload(
        &self,
        _target: UploadTarget<'_, Self>,
    ) -> impl Future<Output = Result<FileObject, Failure>> + Send {
        ready(Err(refused(500, &"the delete route cannot upload files")))
    }

    async fn delete(&self, target: DeleteTarget<'_, Self>) -> Result<FileDeleted, Failure> {
        match target {
            DeleteTarget::OpenAi { call, file_id } => {
                self.openai(call, file_id).await.map_err(files_error)
            }
            DeleteTarget::Azure { call, file_id, .. } => azure::delete(self.0, call, file_id).await,
            DeleteTarget::Config(call) => self.configured(call).await,
        }
    }
}

impl Providers<'_> {
    async fn configured(&self, call: ConfigDelete<'_, Self>) -> Result<FileDeleted, Failure> {
        let resource = Resource::for_delete(self.0, &call)?;
        match call.config {
            FileProviderConfig::GoogleAiStudio => {
                let files = StudioFiles {
                    client: &self.0.shared.client,
                    settings: &self.0.config.sections.studio_identity,
                    timeout: call.timeout,
                };
                files
                    .delete(call.file_id, call.params)
                    .await
                    .map_err(|error| refused(error.status(), &error))
            }
            FileProviderConfig::Mistral | FileProviderConfig::Xai => {
                let files = NativeFiles {
                    config: &self.0.config,
                    client: &self.0.shared.client,
                    provider: call.config,
                    params: RequestParams {
                        api_base: call.params.api_base.map(str::to_owned),
                        api_key: call.params.api_key.cloned(),
                    },
                    timeout: call.timeout,
                };
                files.delete(call.file_id).await.map_err(files_error)
            }
            FileProviderConfig::VertexAi => cloud::vertex(&resource).await,
            FileProviderConfig::Bedrock => cloud::bedrock(&resource).await,
            FileProviderConfig::Anthropic => anthropic::delete(&resource).await,
            FileProviderConfig::Manus => resource.manus().await,
        }
    }

    async fn openai(&self, call: ProviderCall, id: &str) -> Result<FileDeleted, FilesError> {
        let seconds = match call.timeout {
            FineTuningTimeout::Seconds(value) => Some(value),
            FineTuningTimeout::Structured(values) => values
                .read
                .or(values.connect)
                .or(values.write)
                .or(values.pool),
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
            transport: self.0.shared.client.clone(),
            boundaries: Uuid::new_v4,
        };
        api.delete_file(&client, id).await
    }
}

fn files_error(error: FilesError) -> Failure {
    match error {
        FilesError::Status(status) => envelope(status_error_envelope(&status)),
        other => refused(500, &other),
    }
}
