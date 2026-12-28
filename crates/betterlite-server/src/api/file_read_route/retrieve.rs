use std::sync::Arc;

use axum::response::Response;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::file_credentials::catalog::CredentialCatalog;
use betterlite_core::api::file_credentials::routing::{
    ModelGrant, RoutingRequest, handle_model_based_routing,
};
use betterlite_core::api::file_credentials::team::apply_team_credentials;
use betterlite_core::api::file_provider_read::target::ReadAnswer;
use betterlite_core::api::file_read_route::restore_file_id;
use betterlite_core::api::file_upload_options::error::ResourceKind;
use betterlite_core::api::file_upload_options::managed::validate_managed_id;
use betterlite_core::api::managed_resource_ids::is_base64_encoded_unified_id;
use betterlite_core::api::model_credentials::prepare_data_with_credentials;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as JsonMap;
use http::HeaderMap;

use super::errors;
use super::flow::{self, Failure, Flow, Start};
use super::ports::{FileReadFailure, FileReadState, FileReply, Operation};
use super::request::{self, Query};
use super::team::TeamContext;
use crate::api::managed_file_routes::validate_provider_path;
use crate::pre_call::route_type::RouteType;

const MANAGED_FILE_ID_PREFIX: &str = "litellm_proxy";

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
    validate_managed_file(flow.state, flow.principal, file_id).await?;
    flow.absorb().await?;
    let selected = flow.provider(provider_path, query, Some("openai"))?;
    let custom_llm_provider = selected.unwrap_or_else(|| String::from("openai"));
    flow.pre_call(RouteType::FileRetrieve).await?;

    let headers = &flow.parts.headers;
    let routing = model_routing(flow.state, flow.principal, headers, file_id, query).await?;

    if routing.model_enabled && routing.credentials.is_some() {
        return model_read(
            flow,
            file_id,
            routing.credentials.unwrap_or_default(),
            routing.model.unwrap_or_default(),
            routing.original_file_id,
        )
        .await;
    }

    if is_base64_encoded_unified_id(file_id, MANAGED_FILE_ID_PREFIX).is_some() {
        return Err(Failure::Refused(errors::managed_hook_missing()));
    }

    validate_provider_path(provider_path)
        .map_err(|error| Failure::Refused(FileReadFailure::Proxy(error)))?;
    unmanaged_read(flow, file_id, &custom_llm_provider).await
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
    validate_managed_id(
        state.require_managed_files,
        Some(file_id),
        ResourceKind::File,
        state.managed_files.as_deref(),
        principal,
    )
    .await
    .map_err(|error| Failure::Refused(errors::managed(&error)))
}

struct ModelRouting {
    model_enabled: bool,
    credentials: Option<JsonObject>,
    model: Option<String>,
    original_file_id: Option<String>,
}

async fn model_routing<Catalog, Grants>(
    state: &FileReadState<Catalog, Grants>,
    principal: &Principal,
    headers: &HeaderMap,
    file_id: &str,
    query: &Query,
) -> Result<ModelRouting, Failure>
where
    Catalog: CredentialCatalog + Send + Sync + 'static,
    Grants: ModelGrant<Catalog, Error = ProxyException> + Send + Sync + 'static,
{
    let hints = request::model_hints(query, headers);
    let routing = handle_model_based_routing(
        state.catalog.as_deref(),
        state.grants.as_ref(),
        &RoutingRequest {
            file_id,
            hints: &hints,
            check_file_id_encoding: true,
        },
        principal,
    )
    .await
    .map_err(|error| Failure::Refused(errors::routing(error)))?;
    Ok(ModelRouting {
        model_enabled: routing.use_model_routing,
        credentials: routing.credentials,
        model: routing.model,
        original_file_id: routing.original_file_id,
    })
}

async fn model_read<Catalog, Grants>(
    flow: &mut Flow<'_, Catalog, Grants>,
    file_id: &str,
    credentials: JsonObject,
    model: String,
    original_file_id: Option<String>,
) -> Result<Response, Failure>
where
    Catalog: Send + Sync,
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
    let answer = flow::dispatch::read(
        flow.state,
        &flow.data,
        flow::dispatch::ReadRequest {
            operation: Operation::Retrieve,
            file_id: called,
            purpose: None,
            provider: &provider,
            trusted,
        },
    )
    .await
    .map_err(Failure::Refused)?;
    flow::routed_debug(Operation::Retrieve, &model, original_file_id.as_deref());
    finish(flow, answer, Some((file_id, original_file_id.as_deref())))
}

async fn unmanaged_read<Catalog, Grants>(
    flow: &mut Flow<'_, Catalog, Grants>,
    file_id: &str,
    custom_llm_provider: &str,
) -> Result<Response, Failure>
where
    Catalog: CredentialCatalog + Send + Sync + 'static,
    Grants: ModelGrant<Catalog, Error = ProxyException> + Send + Sync + 'static,
{
    flow.data.remove("file_id");
    let mut data = request::typed(&flow.data);
    let team = TeamContext {
        credentials: CredentialSnapshot::new(Vec::new()),
    };
    apply_team_credentials(
        &mut data,
        flow.state.catalog.as_deref(),
        flow.principal,
        custom_llm_provider,
        &team.get(),
    )
    .map_err(|error| Failure::Refused(FileReadFailure::Raised(error.to_string())))?;
    flow.data = request::untyped(&data);
    let answer = flow::dispatch::read(
        flow.state,
        &flow.data,
        flow::dispatch::ReadRequest {
            operation: Operation::Retrieve,
            file_id: file_id.to_owned(),
            purpose: None,
            provider: custom_llm_provider,
            trusted: None,
        },
    )
    .await
    .map_err(Failure::Refused)?;
    finish(flow, answer, None)
}

fn finish<Catalog, Grants>(
    flow: &mut Flow<'_, Catalog, Grants>,
    answer: Option<FileReply>,
    restore: Option<(&str, Option<&str>)>,
) -> Result<Response, Failure> {
    let Some(mut reply) = answer else {
        return flow.finish(&JsonValue::Null);
    };
    if let ReadAnswer::File(file) = &mut reply.answer
        && let Some((requested, original)) = restore
    {
        restore_file_id(file.as_mut(), requested, original);
    }
    flow.hidden = reply.hidden;
    let body = flow::dispatch::listed_response(&reply.answer);
    flow.finish(&body)
}
