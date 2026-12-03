use axum::response::Response;
use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;
use betterlite_core::api::file_credentials::catalog::CredentialCatalog;
use betterlite_core::api::file_credentials::routing::{
    ModelGrant, RoutingRequest, authorized_credentials, handle_model_based_routing,
};
use betterlite_core::api::file_credentials::team::apply_team_credentials;
use betterlite_core::api::file_read_route::{
    ListedResponse, PROVIDER_OR_TARGET_MESSAGE, ROUTER_NOT_INITIALIZED_MESSAGE,
    TARGET_NAMES_MESSAGE, TargetSelection, select_target,
};
use betterlite_core::api::file_routing_ids::legacy::validate_file_list_limit;
use betterlite_core::api::model_credentials::prepare_data_with_credentials;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::errors;
use super::flow::{self, Failure, Flow, Start};
use super::ports::{FileReadFailure, FileReply, Operation};
use super::request::{self, Query};
use super::team::TeamContext;
use crate::pre_call::route_type::RouteType;

pub(super) async fn run<Catalog, Grants>(
    start: Start<'_, Catalog, Grants>,
    provider_path: Option<&str>,
    query: Query,
) -> Response
where
    Catalog: CredentialCatalog + Send + Sync + 'static,
    Grants: ModelGrant<Catalog, Error = ProxyException> + Send + Sync + 'static,
{
    let mut flow = Flow {
        state: start.state,
        principal: start.principal,
        auth: start.auth,
        key: start.key,
        parts: start.parts,
        operation: Operation::List,
        data: JsonMap::new(),
        body_data: JsonMap::new(),
        hidden: JsonMap::new(),
        body: start.body,
    };
    match list(&mut flow, provider_path, &query).await {
        Ok(response) => response,
        Err(failure) => flow::failure::refuse(&mut flow, failure).await,
    }
}

async fn list<Catalog, Grants>(
    flow: &mut Flow<'_, Catalog, Grants>,
    provider_path: Option<&str>,
    query: &Query,
) -> Result<Response, Failure>
where
    Catalog: CredentialCatalog + Send + Sync + 'static,
    Grants: ModelGrant<Catalog, Error = ProxyException> + Send + Sync + 'static,
{
    validate_file_list_limit(query.limit)
        .map_err(|error| Failure::Refused(errors::invalid_limit(error)))?;
    flow.absorb().await?;
    flow.pre_call(RouteType::ListFineTuningJobs).await?;

    let (routed_model, read_reply) = route_read(flow, provider_path, query).await?;
    if let Some(model) = routed_model {
        flow::routed_debug(Operation::List, &model, None);
    }
    let Some(reply) = read_reply else {
        return Err(Failure::Refused(errors::http(
            500,
            PROVIDER_OR_TARGET_MESSAGE,
        )));
    };
    flow.hidden = reply.hidden;
    let body = flow::dispatch::listed_response(&reply.answer);
    finish_list(flow, body).await
}

async fn route_read<Catalog, Grants>(
    flow: &mut Flow<'_, Catalog, Grants>,
    provider_path: Option<&str>,
    query: &Query,
) -> Result<(Option<String>, Option<FileReply>), Failure>
where
    Catalog: CredentialCatalog + Send + Sync + 'static,
    Grants: ModelGrant<Catalog, Error = ProxyException> + Send + Sync + 'static,
{
    let hints = request::model_hints(query, &flow.parts.headers);
    let routing = handle_model_based_routing(
        flow.state.catalog.as_deref(),
        flow.state.grants.as_ref(),
        &RoutingRequest {
            file_id: "",
            hints: &hints,
            check_file_id_encoding: false,
        },
        flow.principal,
    )
    .await
    .map_err(|error| Failure::Refused(errors::routing(error)))?;
    let routed_model = routing.model.clone().filter(|_| routing.use_model_routing);
    let reply = if routing.use_model_routing && routing.credentials.is_some() {
        credential_read(flow, query, &routing.credentials.unwrap_or_default()).await?
    } else {
        target_read(flow, provider_path, query).await?
    };
    Ok((routed_model, reply))
}

async fn target_read<Catalog, Grants>(
    flow: &mut Flow<'_, Catalog, Grants>,
    provider_path: Option<&str>,
    query: &Query,
) -> Result<Option<FileReply>, Failure>
where
    Catalog: CredentialCatalog + Send + Sync + 'static,
    Grants: ModelGrant<Catalog, Error = ProxyException> + Send + Sync + 'static,
{
    let target = select_target(query.target_model_names.as_deref());
    if let TargetSelection::One(target_name) = &target {
        return target_credentials_read(flow, query, target_name).await;
    }
    if let TargetSelection::Many = &target {
        return Err(Failure::Refused(errors::http(400, TARGET_NAMES_MESSAGE)));
    }
    provider_read(flow, provider_path, query).await
}

async fn target_credentials_read<Catalog, Grants>(
    flow: &mut Flow<'_, Catalog, Grants>,
    query: &Query,
    target: &str,
) -> Result<Option<FileReply>, Failure>
where
    Catalog: CredentialCatalog + Send + Sync + 'static,
    Grants: ModelGrant<Catalog, Error = ProxyException> + Send + Sync + 'static,
{
    if flow.state.catalog.is_none() {
        return Err(Failure::Refused(errors::http(
            500,
            ROUTER_NOT_INITIALIZED_MESSAGE,
        )));
    }
    let credentials = authorized_credentials(
        flow.state.catalog.as_deref(),
        flow.state.grants.as_ref(),
        target,
        flow.principal,
        "file list",
    )
    .await
    .map_err(|error| Failure::Refused(errors::routing(error)))?;
    credential_read(flow, query, &credentials).await
}

async fn provider_read<Catalog, Grants>(
    flow: &mut Flow<'_, Catalog, Grants>,
    provider_path: Option<&str>,
    query: &Query,
) -> Result<Option<FileReply>, Failure>
where
    Catalog: CredentialCatalog + Send + Sync + 'static,
    Grants: ModelGrant<Catalog, Error = ProxyException> + Send + Sync + 'static,
{
    let provider = flow
        .provider(provider_path, query, None)?
        .unwrap_or_else(|| String::from("openai"));
    let mut data = request::typed(&flow.data);
    let team = TeamContext {
        credentials: CredentialSnapshot::new(Vec::new()),
    };
    apply_team_credentials(
        &mut data,
        flow.state.catalog.as_deref(),
        flow.principal,
        &provider,
        &team.get(),
    )
    .map_err(|error| Failure::Refused(FileReadFailure::Raised(error.to_string())))?;
    flow.data = request::untyped(&data);
    dispatch_read(
        flow,
        flow::dispatch::ReadRequest {
            operation: Operation::List,
            file_id: String::new(),
            purpose: query.purpose.clone(),
            provider: &provider,
            trusted: None,
        },
    )
    .await
}

async fn finish_list<Catalog, Grants>(
    flow: &mut Flow<'_, Catalog, Grants>,
    mut body: ListedResponse,
) -> Result<Response, Failure>
where
    Catalog: Send + Sync,
    Grants: Send + Sync,
{
    let replaced = flow
        .state
        .hooks
        .success(&mut flow.data, &body)
        .await
        .map_err(Failure::Refused)?;
    if let Some(ListedResponse::File(file)) = replaced {
        body = ListedResponse::File(file);
        flow.hidden = JsonMap::new();
    }
    flow.finish(&body)
}

async fn credential_read<Catalog, Grants>(
    flow: &mut Flow<'_, Catalog, Grants>,
    query: &Query,
    credentials: &JsonObject,
) -> Result<Option<FileReply>, Failure>
where
    Catalog: Send + Sync,
    Grants: Send + Sync,
{
    let provider = flow::provider::credentials_provider(credentials).map_err(Failure::Refused)?;
    let mut data = request::typed(&flow.data);
    let trusted = prepare_data_with_credentials(&mut data, credentials, None, true);
    flow.data = request::untyped(&data);
    dispatch_read(
        flow,
        flow::dispatch::ReadRequest {
            operation: Operation::List,
            file_id: String::new(),
            purpose: query.purpose.clone(),
            provider: &provider,
            trusted,
        },
    )
    .await
}

async fn dispatch_read<Catalog, Grants>(
    flow: &Flow<'_, Catalog, Grants>,
    request: flow::dispatch::ReadRequest<'_>,
) -> Result<Option<FileReply>, Failure>
where
    Catalog: Sync,
    Grants: Sync,
{
    flow::dispatch::read(flow.state, &flow.data, request)
        .await
        .map_err(Failure::Refused)
}
