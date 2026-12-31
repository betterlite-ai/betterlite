use std::sync::Arc;

use axum::response::Response;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::file_credentials::catalog::CredentialCatalog;
use betterlite_core::api::file_credentials::routing::{
    ModelGrant, RoutingRequest, handle_model_based_routing,
};
use betterlite_core::api::file_provider_read::target::ReadAnswer;
use betterlite_core::api::file_read_route::restore_file_id;
use betterlite_core::api::file_upload_options::error::ResourceKind;
use betterlite_core::api::file_upload_options::managed;
use betterlite_core::api::managed_resource_ids::is_base64_encoded_unified_id;
use betterlite_core::api::model_credentials::apply_team_trusted;
use betterlite_core::api::model_credentials::prepare_data_with_credentials;
use betterlite_core::api::model_credentials::{CredentialSource, MetadataPins};
use betterlite_error::proxy_exception::ProxyException;
use betterlite_models::{
    controls::call_params::TrustedCredentials, model_registration::JsonObject,
};
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::errors;
use super::flow::{self, Failure, Flow, Start};
use super::ports::{FileReadFailure, FileReadState, Operation, ReadCall};
use super::request::{self, Query};
use super::team::TeamContext;
use crate::pre_call::route_type::RouteType;

pub(super) async fn run<Catalog, Grants>(
    start: Start<'_, Catalog, Grants>,
    file_id: String,
    provider_path: Option<&str>,
    query: Query,
) -> Response
where
    Catalog: CredentialCatalog + Send + Sync + 'static,
    Grants: ModelGrant<Catalog, Error = ProxyException> + Send + Sync + 'static,
{
    let mut data = JsonMap::new();
    data.insert(String::from("file_id"), JsonValue::String(file_id.clone()));
    let mut flow = Flow {
        state: start.state,
        principal: start.principal,
        auth: start.auth,
        key: start.key,
        parts: start.parts,
        operation: Operation::Retrieve,
        data,
        body_data: JsonMap::new(),
        hidden: JsonMap::new(),
        body: start.body,
    };
    match retrieve(&mut flow, &file_id, provider_path, &query).await {
        Ok(response) => response,
        Err(failure) => {
            flow::failure::refuse(
                Arc::clone(&flow.state.hooks),
                flow.data,
                flow.operation,
                failure,
            )
            .await
        }
    }
}

async fn retrieve<Catalog, Grants>(
    flow: &mut Flow<'_, Catalog, Grants>,
    file_id: &str,
    provider_path: Option<&str>,
    query: &Query,
) -> Result<Response, Failure>
where
    Catalog: CredentialCatalog + Send + Sync + 'static,
    Grants: ModelGrant<Catalog, Error = ProxyException> + Send + Sync + 'static,
{
    // Managed-ID errors take precedence over body parsing and provider selection.
    validate_managed_file(flow.state, flow.principal, file_id).await?;
    flow.absorb().await?;
    flow.pre_call(RouteType::FileRetrieve).await?;

    let hints = request::model_hints(query, &flow.parts.headers, &flow.data);
    let catalog = flow.state.catalog.as_deref();
    let private = catalog.and_then(CredentialSource::for_metadata);
    let source = private.as_ref().or(catalog);
    let routing = handle_model_based_routing(
        source,
        flow.state.grants.as_ref(),
        &RoutingRequest {
            file_id,
            hints: &hints,
            check_file_id_encoding: true,
        },
        flow.principal,
    )
    .await
    .map_err(|error| Failure::Refused(errors::routing(error)))?;

    if routing.use_model_routing
        && let Some(credentials) = routing.credentials
    {
        return model_read(
            flow,
            file_id,
            (credentials, private),
            routing.model.unwrap_or_default(),
            routing.original_file_id,
        )
        .await;
    }

    if is_base64_encoded_unified_id(file_id, managed::MANAGED_FILE_ID_PREFIX).is_some() {
        return Err(Failure::Refused(errors::managed_hook_missing()));
    }

    let selected = flow.provider(provider_path, query, Some("openai"))?;
    let provider = selected.as_deref().unwrap_or("openai");
    let trusted = prepare_team_read(flow, provider, source)?;
    let pins = private.and_then(CredentialSource::metadata_pins);
    flow.finish_retrieve(file_id.to_owned(), provider, (trusted, pins), None)
        .await
}

async fn validate_managed_file<Catalog, Grants>(
    state: &FileReadState<Catalog, Grants>,
    principal: &Principal,
    file_id: &str,
) -> Result<(), Failure>
where
    Catalog: Send + Sync,
    Grants: Send + Sync,
{
    managed::validate_managed_id(
        state.require_managed_files,
        Some(file_id),
        ResourceKind::File,
        state.managed_files.as_deref(),
        principal,
    )
    .await
    .map_err(|error| Failure::Refused(errors::managed(&error)))
}

async fn model_read<Catalog, Grants>(
    flow: &mut Flow<'_, Catalog, Grants>,
    file_id: &str,
    (credentials, private): (JsonObject, Option<Catalog>),
    model: String,
    original_file_id: Option<String>,
) -> Result<Response, Failure>
where
    Catalog: CredentialCatalog + Send + Sync,
    Grants: Send + Sync,
{
    let provider = flow::provider::credentials_provider(&credentials).map_err(Failure::Refused)?;
    let mut data = request::typed(&flow.data);
    let trusted =
        prepare_data_with_credentials(&mut data, &credentials, original_file_id.as_deref(), true);
    flow.data = request::untyped(&data);
    let called = flow
        .data
        .get("file_id")
        .and_then(JsonValue::as_str)
        .map_or_else(|| file_id.to_owned(), str::to_owned);
    let routed = RoutedFile {
        model: &model,
        requested: file_id,
        original: original_file_id.as_deref(),
    };
    let pins = private.and_then(CredentialSource::metadata_pins);
    flow.finish_retrieve(called, &provider, (trusted, pins), Some(routed))
        .await
}

fn prepare_team_read<Catalog, Grants>(
    flow: &mut Flow<'_, Catalog, Grants>,
    custom_llm_provider: &str,
    catalog: Option<&Catalog>,
) -> Result<Option<TrustedCredentials>, Failure>
where
    Catalog: CredentialCatalog,
{
    flow.data.remove("file_id");
    let mut data = request::typed(&flow.data);
    let team = TeamContext {
        credentials: CredentialSnapshot::new(Vec::new()),
    };
    let trusted = apply_team_trusted(
        &mut data,
        catalog,
        flow.principal,
        custom_llm_provider,
        &team.get(),
    )
    .map_err(|error| Failure::Refused(FileReadFailure::Raised(error.to_string())))?;
    flow.data = request::untyped(&data);
    Ok(trusted)
}

struct RoutedFile<'route> {
    model: &'route str,
    requested: &'route str,
    original: Option<&'route str>,
}

impl<Catalog, Grants> Flow<'_, Catalog, Grants>
where
    Catalog: Send + Sync,
    Grants: Send + Sync,
{
    async fn finish_retrieve(
        &mut self,
        file_id: String,
        provider: &str,
        (mut trusted, private): (Option<TrustedCredentials>, Option<MetadataPins>),
        routed: Option<RoutedFile<'_>>,
    ) -> Result<Response, Failure> {
        if let (Some(target), Some(fields)) = (&mut trusted, private) {
            *target = fields.map_err(|error| Failure::Refused(FileReadFailure::Proxy(error)))?;
        }
        let mut kwargs = request::read_kwargs(&self.data, provider);
        if let Some(key) = trusted.as_ref().and_then(|pins| pins.values.get("api_key")) {
            kwargs.api_key = Some(key.clone());
        }
        let call = ReadCall {
            operation: Operation::Retrieve,
            file_id,
            purpose: None,
            kwargs,
            trusted,
        };
        let answer = self.state.sdk.read(&call).await.map_err(Failure::Refused)?;
        if let Some(details) = &routed {
            flow::routed_debug(Operation::Retrieve, details.model, details.original);
        }
        let Some(mut reply) = answer else {
            return self.finish(&JsonValue::Null);
        };
        if let ReadAnswer::File(file) = &mut reply.answer
            && let Some(details) = routed
        {
            restore_file_id(file.as_mut(), details.requested, details.original);
        }
        self.hidden = reply.hidden;
        let body = flow::dispatch::listed_response(&reply.answer);
        self.finish(&body)
    }
}
