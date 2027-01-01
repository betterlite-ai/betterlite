use std::error::Error;

use async_trait::async_trait;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::auth_model_lists::wildcard::ExpansionContext;
use betterlite_config::sections::file_upload_routing::{Settings, get_files_provider_config};
use betterlite_error::proxy_exception::ProxyException;
use betterlite_http::client_kind::ClientKind;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::files::records::{CreatePurpose, FileObject, FilesPurpose};
use secrecy::SecretString;

use super::error::{Refusal, RouteError, UploadPolicyError, UploadPolicyError::Proxy};
use super::executed::{ExecutedProbe, ExecutedSelection, executed_batch_input_model};
use crate::api::executed_batch_input::row::batch_error;
use crate::api::file_credentials::catalog::CredentialCatalog;
use crate::api::file_credentials::routing::{ModelGrant, authorized_credentials};
use crate::api::file_credentials::team::get_team_provider_credentials;
use crate::api::file_provider_write::service::FileWrite;
use crate::api::file_provider_write::{FileWriteProviders, UploadInput, WriteParams};
use crate::api::file_routing_ids::RoutingIdType;
use crate::api::file_routing_ids::routing::encode_file_id_with_model;
use crate::api::file_storage_contracts::storage::{FileContentRepository, LITELLM_DB_BACKEND_NAME};
use crate::api::file_storage_service::projection::StoredFile;
use crate::api::file_storage_service::service::{
    StorageUpload, StorageUploadDeps, upload_file_to_storage_backend,
};
use crate::api::file_upload_route::Purpose;
use crate::api::managed_file_routes::provider::Provider;
use crate::api::model_credentials::CredentialSource;
use crate::api::model_credentials::trusted_snapshot;

pub const FILE_UPLOAD_CONTEXT: &str = "file upload";
// LITELLM_DB_STORAGE_BACKEND_NAME spelled out, since a const cannot format the shared name in
const LITELLM_DB_REFUSED: &str = "target_storage=litellm_db is not a storage a caller can pick: LiteLLM chooses it on its own for the batch input files of a model whose batches it runs itself, so upload with purpose=batch and name that model instead of target_storage";

// Router.acreate_file(model=router_model, **request): B8353's load-balanced upload, a port since core cannot depend on the router crate
#[async_trait]
pub trait RouterFileCreate<Logger: Sync, Client: Sync>: Sync {
    type Error: Error + Send + Sync + 'static;

    async fn acreate_file(
        &self,
        model: &str,
        request: &UploadInput<Logger, Client>,
    ) -> Result<FileObject, Self::Error>;
}

// what route_create_file reaches through the proxy: router is the llm_router's catalog and balancer its acreate_file
pub struct RouteDeps<'deps, Catalog, Grants, Providers, Repo, Balancer> {
    pub router: Option<&'deps Catalog>,
    pub balancer: Option<&'deps Balancer>,
    pub grants: &'deps Grants,
    pub probe: ExecutedProbe<'deps>,
    pub expansion: &'deps ExpansionContext<'deps>,
    pub write: &'deps FileWrite<'deps, Providers>,
    pub storage: StorageUploadDeps<'deps, Repo>,
    pub files: &'deps Settings,
}

// route_create_file's arguments; upload is the _create_file_request with the caller's kwargs in its params
pub struct RouteRequest<'request, Logger, Client, Selection = &'request str> {
    pub upload: UploadInput<Logger, Client>,
    pub principal: &'request Principal,
    pub team_id: Option<&'request str>,
    pub target_model_names: &'request [String],
    pub is_router_model: bool,
    pub router_model: Option<&'request str>,
    pub custom_llm_provider: Selection,
    pub model: Option<&'request str>,
    pub target_storage: Option<&'request str>,
}

// a storage backend's file keeps its hidden storage fields; a provider's file is the provider's answer
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RoutedFile {
    Stored(StoredFile),
    Provider(FileObject),
}

type Routed<Catalog, Grants, Providers, Balancer> = Result<
    RoutedFile,
    RouteError<
        <Catalog as CredentialSource>::Error,
        <Grants as ModelGrant<Catalog>>::Error,
        <Providers as FileWriteProviders>::Error,
        <Balancer as RouterFileCreate<
            <Providers as FileWriteProviders>::Logger,
            <Providers as FileWriteProviders>::Client,
        >>::Error,
    >,
>;

// route_create_file: explicit or executed storage, then the named model, managed targets, the legacy balancer, files_settings
pub async fn route_create_file<'request, Catalog, Grants, Providers, Repo, Balancer, Selection>(
    deps: RouteDeps<'_, Catalog, Grants, Providers, Repo, Balancer>,
    request: RouteRequest<'request, Providers::Logger, Providers::Client, Selection>,
) -> Routed<Catalog, Grants, Providers, Balancer>
where
    Catalog: CredentialCatalog + Sync,
    Grants: ModelGrant<Catalog> + Sync,
    Providers: FileWriteProviders<Logger: Send, Client: Send>,
    Repo: FileContentRepository,
    Balancer: RouterFileCreate<Providers::Logger, Providers::Client>,
    Provider<'request>: From<Selection>,
    Selection: Send,
{
    let explicit = request
        .target_storage
        .filter(|storage| !storage.is_empty() && *storage != "default");
    if explicit == Some(LITELLM_DB_BACKEND_NAME) {
        let refusal = Refusal(LITELLM_DB_REFUSED.to_owned(), "target_storage");
        return Err(RouteError::Policy(UploadPolicyError::from(refusal)));
    }
    let upload = &request.upload;
    let purpose = upload_purpose(upload).map_err(Proxy)?;
    let selection = ExecutedSelection {
        purpose: purpose.name,
        model: request.model,
        target_model_names: request.target_model_names,
        principal: request.principal,
        team_id: request.team_id,
        explicit_storage: explicit,
    };
    let executed =
        executed_batch_input_model(deps.router, deps.grants, deps.probe, &selection).await?;
    let storage = explicit.or_else(|| executed.is_some().then_some(LITELLM_DB_BACKEND_NAME));
    let Some(target_storage) = storage else {
        return provider_upload(&deps, request).await;
    };
    let targets = executed.map_or_else(|| request.target_model_names.to_vec(), |model| vec![model]);
    let stored = StorageUpload {
        content: &upload.file.data,
        filename: upload.file.filename.as_deref(),
        content_type: upload.file.content_type.as_deref(),
        purpose: purpose.kind,
        target_storage,
        target_model_names: &targets,
    };
    Ok(RoutedFile::Stored(
        upload_file_to_storage_backend(stored, deps.storage).await?,
    ))
}

// the branches past storage: the named model's credentials, then managed targets, the legacy balancer, or files_settings
async fn provider_upload<'request, Catalog, Grants, Providers, Repo, Balancer, Selection>(
    deps: &RouteDeps<'_, Catalog, Grants, Providers, Repo, Balancer>,
    request: RouteRequest<'request, Providers::Logger, Providers::Client, Selection>,
) -> Routed<Catalog, Grants, Providers, Balancer>
where
    Catalog: CredentialCatalog + Sync,
    Grants: ModelGrant<Catalog> + Sync,
    Providers: FileWriteProviders<Logger: Send, Client: Send>,
    Repo: Sync,
    Balancer: RouterFileCreate<Providers::Logger, Providers::Client>,
    Provider<'request>: From<Selection>,
    Selection: Send,
{
    if let Some(model) = request.model {
        let call = ModelUpload {
            upload: request.upload,
            principal: request.principal,
            model,
        };
        let uploaded = model_upload(deps.router, deps.grants, deps.write, call).await;
        return uploaded.map(RoutedFile::Provider);
    }
    if !request.target_model_names.is_empty() {
        let missing = Box::new(batch_error(500, "Managed files hook not found"));
        return Err(RouteError::Policy(Proxy(missing)));
    }
    let (mut upload, principal) = (request.upload, request.principal);
    let legacy = deps.files.batch_loadbalancing && request.is_router_model;
    if legacy && let Some(model) = request.router_model {
        let balancer = deps.balancer.ok_or(RouteError::RouterMissing)?;
        let file = balancer.acreate_file(model, &upload).await;
        return file.map(RoutedFile::Provider).map_err(RouteError::Router);
    }
    let selected = Provider::from(request.custom_llm_provider);
    let provider = selected.name();
    let team = get_team_provider_credentials(deps.router, principal, provider, deps.expansion)?;
    if let Some(credentials) = team.or_else(|| (provider == "vertex_ai").then(JsonObject::new)) {
        upload.params.credentials = Some(trusted_snapshot(&credentials));
        apply_kwargs(&mut upload.params, &credentials);
    }
    let settings = deps.files.files_settings.as_deref();
    let config = get_files_provider_config(settings, provider);
    // Malformed settings fail first, but a bad path needs no settings to be rejected.
    if config.is_ok() || (settings.is_none() && matches!(selected, Provider::Path(_))) {
        selected.validate().map_err(|err| Proxy(err.exception()))?;
    }
    if let Some(Json::Object(overrides)) = config? {
        apply_kwargs(&mut upload.params, &overrides);
    }
    upload.custom_llm_provider = Some(Some(provider.to_owned()));
    let write = deps.write.create_file(ClientKind::Asynchronous, &upload);
    Ok(RoutedFile::Provider(write.await?))
}

// the upload a named model routes: its file, the caller it is authorized for, and the model
struct ModelUpload<'call, Logger, Client> {
    upload: UploadInput<Logger, Client>,
    principal: &'call Principal,
    model: &'call str,
}

// the explicit model: its authorized credentials, its provider, and the provider's id encoded with the model
async fn model_upload<Catalog, Grants, Providers, RouterError>(
    router: Option<&Catalog>,
    grants: &Grants,
    write: &FileWrite<'_, Providers>,
    call: ModelUpload<'_, Providers::Logger, Providers::Client>,
) -> Result<FileObject, RouteError<Catalog::Error, Grants::Error, Providers::Error, RouterError>>
where
    Catalog: CredentialCatalog + Sync,
    Grants: ModelGrant<Catalog> + Sync,
    Providers: FileWriteProviders<Logger: Send, Client: Send>,
    RouterError: Error + 'static,
{
    let (principal, model) = (call.principal, call.model);
    let credentials =
        authorized_credentials(router, grants, model, principal, FILE_UPLOAD_CONTEXT).await?;
    let Some(Json::Text(provider)) = credentials.get("custom_llm_provider") else {
        return Err(RouteError::ProviderMissing {
            model: model.to_owned(),
        });
    };
    Provider::Model(provider)
        .validate()
        .map_err(|error| Proxy(error.exception()))?;
    let mut upload = call.upload;
    upload.custom_llm_provider = Some(Some(provider.clone()));
    upload.params.credentials = Some(trusted_snapshot(&credentials));
    apply_kwargs(&mut upload.params, &credentials);
    if let Some(key) = router.and_then(|catalog| catalog.provider_secret(model, None)) {
        upload.params.api_key = Some(key);
    }
    let mut file = write.create_file(ClientKind::Asynchronous, &upload).await?;
    if !file.id.is_empty() {
        let encoded = encode_file_id_with_model(&file.id, model, RoutingIdType::File);
        tracing::debug!("Encoded file ID: {} -> {encoded} (model: {model})", file.id);
        file.id = encoded;
    }
    Ok(file)
}

fn upload_purpose<Logger, Client>(
    upload: &UploadInput<Logger, Client>,
) -> Result<Purpose<'_>, Box<ProxyException>> {
    let extra = upload.extra_body.as_ref();
    if let Some(name) = extra.and_then(|fields| fields.get("purpose")) {
        return Purpose::try_from(name.as_str());
    }
    let kind = files_purpose(upload.purpose);
    let name = upload.purpose.wire_name();
    Ok(Purpose { kind, name })
}

// the CreateFileRequest purposes as OpenAIFilesPurpose, the storage record's field
const fn files_purpose(purpose: CreatePurpose) -> FilesPurpose {
    match purpose {
        CreatePurpose::Assistants => FilesPurpose::Assistants,
        CreatePurpose::Batch => FilesPurpose::Batch,
        CreatePurpose::FineTune => FilesPurpose::FineTune,
        CreatePurpose::Messages => FilesPurpose::Messages,
    }
}

// dict.update of a credential map into the request, for the GenericLiteLLMParams fields acreate_file reads
pub fn apply_kwargs<Logger, Client>(params: &mut WriteParams<Logger, Client>, kwargs: &JsonObject) {
    for (name, value) in kwargs {
        let text = match value {
            Json::Text(text) => Some(text.clone()),
            Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => None,
        };
        match name.as_str() {
            "api_base" => params.api_base = text,
            "api_key" => params.api_key = text.map(SecretString::from),
            "api_version" => params.api_version = text,
            "organization" => params.organization = text,
            "max_retries" => {
                params.max_retries = match value {
                    Json::Number(number) => number.as_i64(),
                    Json::Null
                    | Json::Bool(_)
                    | Json::Text(_)
                    | Json::List(_)
                    | Json::Object(_) => None,
                };
            }
            _ => {}
        }
    }
}
