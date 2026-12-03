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
use betterlite_models::controls::call_params::TrustedCredentials;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::errors;
use super::flow::{self, Failure, Flow, Start};
use super::ports::{FileReadFailure, FileReply, Operation};
use super::request::{self, Query};
use super::team::TeamContext;
use crate::pre_call::route_type::RouteType;

pub(super) trait FileListCatalog: CredentialCatalog + Send + Sync + 'static {}

impl<Catalog> FileListCatalog for Catalog where Catalog: CredentialCatalog + Send + Sync + 'static {}

pub(super) trait FileListGrants<Catalog>:
    ModelGrant<Catalog, Error = ProxyException> + Send + Sync + 'static
where
    Catalog: FileListCatalog,
{
}

impl<Catalog, Grants> FileListGrants<Catalog> for Grants
where
    Catalog: FileListCatalog,
    Grants: ModelGrant<Catalog, Error = ProxyException> + Send + Sync + 'static,
{
}

pub(super) async fn run<Catalog, Grants>(
    start: Start<'_, Catalog, Grants>,
    provider_path: Option<&str>,
    query: Query,
) -> Response
where
    Catalog: FileListCatalog,
    Grants: FileListGrants<Catalog>,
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
    Catalog: FileListCatalog,
    Grants: FileListGrants<Catalog>,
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
    Catalog: FileListCatalog,
    Grants: FileListGrants<Catalog>,
{
    let (model, routed_credentials) = model_route(flow, query).await?;
    let credentials = match routed_credentials {
        Some(credentials) => CredentialInput::Model(credentials),
        None => target_credentials(flow, provider_path, query).await?,
    };
    let reply = credential_read(flow, query, credentials).await?;
    Ok((model, reply))
}

async fn model_route<Catalog, Grants>(
    flow: &Flow<'_, Catalog, Grants>,
    query: &Query,
) -> Result<(Option<String>, Option<JsonObject>), Failure>
where
    Catalog: FileListCatalog,
    Grants: FileListGrants<Catalog>,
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
    let model = routing.model.clone().filter(|_| routing.use_model_routing);
    let credentials = routing
        .use_model_routing
        .then_some(routing.credentials)
        .flatten();
    Ok((model, credentials))
}

async fn target_credentials<Catalog, Grants>(
    flow: &mut Flow<'_, Catalog, Grants>,
    provider_path: Option<&str>,
    query: &Query,
) -> Result<CredentialInput, Failure>
where
    Catalog: FileListCatalog,
    Grants: FileListGrants<Catalog>,
{
    match select_target(query.target_model_names.as_deref()) {
        TargetSelection::One(target) => {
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
            Ok(CredentialInput::Model(credentials))
        }
        TargetSelection::Many => Err(Failure::Refused(errors::http(400, TARGET_NAMES_MESSAGE))),
        TargetSelection::Missing => {
            let provider = flow
                .provider(provider_path, query, None)?
                .unwrap_or_else(|| String::from("openai"));
            Ok(CredentialInput::Team(provider))
        }
    }
}

enum CredentialInput {
    Model(JsonObject),
    Team(String),
}

async fn credential_read<Catalog, Grants>(
    flow: &mut Flow<'_, Catalog, Grants>,
    query: &Query,
    input: CredentialInput,
) -> Result<Option<FileReply>, Failure>
where
    Catalog: CredentialCatalog + Send + Sync + 'static,
    Grants: Send + Sync + 'static,
{
    let mut data = request::typed(&flow.data);
    let (provider, trusted) = prepare_credentials(flow, &mut data, input)?;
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

fn prepare_credentials<Catalog, Grants>(
    flow: &Flow<'_, Catalog, Grants>,
    data: &mut JsonObject,
    input: CredentialInput,
) -> Result<(String, Option<TrustedCredentials>), Failure>
where
    Catalog: CredentialCatalog + Sync,
    Grants: Sync,
{
    match input {
        CredentialInput::Model(credentials) => {
            let provider =
                flow::provider::credentials_provider(&credentials).map_err(Failure::Refused)?;
            let trusted = prepare_data_with_credentials(data, &credentials, None, true);
            Ok((provider, trusted))
        }
        CredentialInput::Team(provider) => {
            let team = TeamContext {
                credentials: CredentialSnapshot::new(Vec::new()),
            };
            apply_team_credentials(
                data,
                flow.state.catalog.as_deref(),
                flow.principal,
                &provider,
                &team.get(),
            )
            .map_err(|error| Failure::Refused(FileReadFailure::Raised(error.to_string())))?;
            Ok((provider, None))
        }
    }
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

async fn dispatch_read<Catalog, Grants>(
    flow: &Flow<'_, Catalog, Grants>,
    request: flow::dispatch::ReadRequest<'_>,
) -> Result<Option<FileReply>, Failure>
where
    Catalog: Send + Sync,
    Grants: Send + Sync,
{
    flow::dispatch::read(flow.state, &flow.data, request)
        .await
        .map_err(Failure::Refused)
}
