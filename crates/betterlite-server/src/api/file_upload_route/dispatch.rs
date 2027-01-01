use super::provider::{Providers, scalar_timeout};
use super::{AzureSettings, Call, Failure, Provider, internal};
use crate::api::batch_create_route::access::ModelAccess;
use crate::api::batch_list_route::credentials::NoProviders;
use crate::api::file_content_route::catalog::{ConfigCatalog, failed};
use crate::api::file_content_route::ports::CatalogSlot as _;
use crate::api::fine_tuning_routes::ports::TuningError;
use crate::state::shared::Shared;
use async_trait::async_trait;
use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;
use betterlite_auth::auth_model_lists::wildcard::ExpansionContext;
use betterlite_auth::resolved_key::auth::readers::team_id;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::executed_batch_input::provider::HttpFilesApiProbe;
use betterlite_core::api::file_azure_storage::AzureFileStorageDeps;
use betterlite_core::api::file_credentials::routing::AuthorizedCredentialsError;
use betterlite_core::api::file_provider_write::service::FileWrite;
use betterlite_core::api::file_provider_write::{
    FileWriteError, UploadInput, WriteParams, WriteTimeout,
};
use betterlite_core::api::file_storage_service::error::StorageServiceError;
use betterlite_core::api::file_storage_service::factory::StorageBackendDeps;
use betterlite_core::api::file_storage_service::service::StorageUploadDeps;
use betterlite_core::api::file_upload_options::FileCreationParams;
use betterlite_core::api::file_upload_route::validation::Checked;
use betterlite_core::api::file_upload_routing::error::{RouteError, UploadPolicyError};
use betterlite_core::api::file_upload_routing::executed::ExecutedProbe;
use betterlite_core::api::file_upload_routing::passthrough::{
    DeploymentModels, PassthroughUpload, validate_passthrough_upload,
};
use betterlite_core::api::file_upload_routing::route::{
    RouteDeps, RouteRequest, RoutedFile, RouterFileCreate, apply_kwargs, route_create_file,
};
use betterlite_core::api::model_credentials::trusted_snapshot;
use betterlite_core::api::resource_sdk_settings::ResourceSdkSettings;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_db::auxiliary_repository::file_content::ManagedFileContentRepository;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_http::client_kind::ClientKind;
use betterlite_logging::azure_storage_logging::{
    chain::UnwiredChainFactory, filename::RandomIds, transport::PooledTransport,
};
use betterlite_logging::datadog_logging::clock::SystemClock;
use betterlite_models::resolution::CatalogTables;
use betterlite_models::{decisions::Json, model_registration::JsonObject};
use betterlite_openai::files::records::{ExpiresAfter, FileObject};
use chrono::Utc;
use futures_util::future::{BoxFuture, FutureExt as _};
use std::sync::Arc;
use uuid::Uuid;

impl DeploymentModels for ConfigCatalog {
    fn model_list(
        &self,
        model_name: &str,
        team_id: Option<&str>,
    ) -> Result<Vec<JsonObject>, ProxyException> {
        let snapshot = self.router.catalog_snapshot();
        let indexes = self.router.indexes_snapshot();
        let queries = self.router.catalog_queries(&snapshot, &indexes);
        let rows = queries
            .lookup
            .get_model_list(Some(model_name), team_id)
            .map_err(|error| failed(&error))?;
        Ok(rows.into_iter().map(|row| row.model_info).collect())
    }
}

impl Call<'_> {
    pub(super) fn passthrough(
        &self,
        purpose: &str,
        params: &FileCreationParams,
    ) -> Result<(), Failure> {
        let catalog = ModelAccess::new(self.server).catalog.current();
        let check = PassthroughUpload {
            purpose,
            target_model_names: &params.target_model_names,
            model: params.model.as_deref(),
            target_storage: Some(&params.target_storage),
            team_id: team_id(self.key),
        };
        validate_passthrough_upload(&check, catalog.as_deref()).map_err(|issue| match issue {
            UploadPolicyError::Proxy(exception) => Failure::Proxy(exception),
            UploadPolicyError::Source { source, .. } => Failure::from(source),
            UploadPolicyError::Unauthorized(never) => match never {},
        })
    }

    pub(super) fn dispatch<'request>(
        &'request self,
        checked: Checked<'request>,
        provider: Provider<'request>,
        model: Option<&'request str>,
        expires: Option<ExpiresAfter>,
    ) -> BoxFuture<'request, Result<Option<FileObject>, Failure>> {
        Box::pin(async move {
            let (purpose, extra_body) = checked.purpose.sdk_fields();
            let params = WriteParams {
                api_key: None,
                api_base: None,
                api_version: None,
                organization: None,
                timeout: None,
                request_timeout: None,
                max_retries: None,
                passthrough: self.data.get("passthrough").and_then(JsonValue::as_bool),
                litellm_call_id: None,
                id: None,
                logger: Some(()),
                client: None,
                credentials: None,
            };
            let upload = UploadInput {
                file: checked.file,
                purpose,
                expires_after: expires,
                custom_llm_provider: None,
                extra_headers: None,
                extra_body,
                params,
            };
            let request = RouteRequest {
                upload,
                principal: self.principal,
                team_id: team_id(self.key),
                target_model_names: &checked.params.target_model_names,
                is_router_model: model.is_some(),
                router_model: model,
                custom_llm_provider: provider,
                model: checked.params.model.as_deref(),
                target_storage: Some(&checked.params.target_storage),
            };
            Box::pin(self.route(request)).await
        })
    }
    async fn route<'request>(
        &self,
        request: RouteRequest<'request, (), (), Provider<'request>>,
    ) -> Result<Option<FileObject>, Failure> {
        let (shared, sections) = (&self.server.shared, &self.server.config.sections);
        let tables = CatalogTables::new(Arc::clone(&shared.model_cost));
        let snapshot = tables.model_cost.load();
        let context = tables.context(&snapshot);
        let write = FileWrite {
            providers: Providers(self.server),
            settings: ResourceSdkSettings::from(&sections.resource_sdk_settings),
            resolution: &context,
            clock: || Utc::now().fixed_offset(),
            call_ids: Uuid::new_v4,
            secrets: shared.live_secrets.clone(),
        };
        let access = ModelAccess::new(self.server);
        let catalog = access.catalog.current();
        let balancer = Balance(self, &write);
        let getter = &write.providers;
        let deps = RouteDeps {
            router: catalog.as_deref(),
            balancer: Some(&balancer),
            grants: &access.grants,
            probe: ExecutedProbe {
                probe: &HttpFilesApiProbe { getter },
                context: &context,
            },
            expansion: &ExpansionContext {
                providers: &NoProviders,
                credentials: &CredentialSnapshot::default(),
                deployments: None,
            },
            write: &write,
            storage: storage(shared, self.azure.cloned()),
            files: &sections.file_upload_routing,
        };
        let routed = Box::pin(route_create_file(deps, request)).await;
        Ok(Some(match routed.map_err(route_error)? {
            RoutedFile::Stored(stored) => stored.file,
            RoutedFile::Provider(file) => file,
        }))
    }
}

struct Balance<'call>(
    &'call Call<'call>,
    &'call FileWrite<'call, Providers<'call>>,
);

#[async_trait]
impl RouterFileCreate<(), ()> for Balance<'_> {
    type Error = Failure;
    async fn acreate_file(
        &self,
        model: &str,
        request: &UploadInput<(), ()>,
    ) -> Result<FileObject, Failure> {
        let access = ModelAccess::new(self.0.server);
        let sections = &self.0.server.config.sections;
        let timeouts = (&self.0.data, &sections.routing_timeouts);
        let credentials = access
            .upload_params(self.0.principal, model, self.1.resolution, timeouts)
            .await
            .map_err(|issue| match issue {
                TuningError::Proxy(proxy) => Failure::Proxy(proxy),
                TuningError::Http { status, detail } => Failure::Http { status, detail },
                TuningError::Raised { message, .. } => Failure::Other(message),
            })?;
        let mut upload = request.clone();
        if let Some(Json::Text(name)) = credentials.get("custom_llm_provider") {
            Provider::Model(name)
                .validate()
                .map_err(|error| Failure::Proxy(error.exception()))?;
            upload.custom_llm_provider = Some(Some(name.clone()));
        }
        upload_options(&mut upload, credentials)?;
        self.1
            .create_file(ClientKind::Asynchronous, &upload)
            .boxed()
            .await
            .map_err(|error| route_error(RouteError::Write(error)))
    }
}

fn upload_options(upload: &mut UploadInput<(), ()>, mut params: JsonObject) -> Result<(), Failure> {
    apply_kwargs(&mut upload.params, &params);
    if let Some(headers) = params.shift_remove("extra_headers") {
        upload.extra_headers =
            transcode(&headers).map_err(|_error| internal("Invalid extra_headers"))?;
    }
    upload.params.timeout = match params.shift_remove("timeout") {
        Some(value @ Json::Object(_)) => Some(WriteTimeout::Structured(
            transcode(&value).map_err(|_error| internal("Invalid timeout"))?,
        )),
        value => scalar_timeout("timeout", value)?.map(WriteTimeout::Value),
    };
    let fallback = params.shift_remove("request_timeout");
    upload.params.request_timeout = scalar_timeout("request_timeout", fallback)?;
    // The private snapshot takes text only, and apply_kwargs omits Vertex fields.
    for field in ["vertex_credentials", "vertex_ai_credentials"] {
        if let Some(value @ Json::Object(_)) = params.get_mut(field) {
            *value = Json::Text(serde_json::to_string(value).map_err(internal)?);
        }
    }
    if let Some(Json::Bool(flag)) = params.get("custom_endpoint") {
        params.insert("custom_endpoint".to_owned(), Json::Text(flag.to_string()));
    }
    upload.params.credentials = Some(trusted_snapshot(&params));
    Ok(())
}

fn storage(
    shared: &Shared,
    azure_settings: Option<AzureSettings>,
) -> StorageUploadDeps<'static, ManagedFileContentRepository<'static>> {
    let environment = Arc::new(shared.environment.clone());
    let auth = Arc::clone(&environment);
    let client = shared.client.clone();
    let azure = AzureFileStorageDeps {
        transport: Arc::new(PooledTransport { client }),
        clock: Arc::new(SystemClock),
        environment,
        ids: Arc::new(RandomIds),
        chain_factory: Arc::new(UnwiredChainFactory { environment: auth }),
    };
    StorageUploadDeps {
        backend: StorageBackendDeps {
            azure,
            azure_settings,
            database: None,
        },
        clock: &SystemClock,
        ids: &RandomIds,
    }
}

fn route_error(error: RouteError<ProxyException, ProxyException, Failure, Failure>) -> Failure {
    match error {
        RouteError::Policy(UploadPolicyError::Proxy(proxy))
        | RouteError::Storage(StorageServiceError::Proxy(proxy)) => Failure::Proxy(proxy),
        RouteError::Write(FileWriteError::Provider(issue)) | RouteError::Router(issue) => issue,
        RouteError::Write(FileWriteError::TimeoutText { .. }) => {
            internal("Invalid timeout or request_timeout")
        }
        RouteError::Credentials(AuthorizedCredentialsError::Unauthorized(denial))
        | RouteError::Policy(UploadPolicyError::Unauthorized(denial)) => Failure::from(denial),
        other @ (RouteError::Credentials(_)
        | RouteError::Policy(_)
        | RouteError::Storage(_)
        | RouteError::Write(_)
        | RouteError::Team(_)
        | RouteError::Settings(_)
        | RouteError::RouterMissing
        | RouteError::ProviderMissing { .. }) => internal(other),
    }
}
