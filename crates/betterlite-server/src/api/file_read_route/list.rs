use axum::body::Body;
use axum::response::Response;
use betterlite_core::api::file_credentials::catalog::CredentialCatalog;
use betterlite_core::api::file_credentials::routing::{
    ModelGrant, RoutingRequest, authorized_credentials, handle_model_based_routing,
};
use betterlite_core::api::file_credentials::team::apply_team_credentials;
use betterlite_core::api::file_read_route::{TargetSelection, select_target};
use betterlite_core::api::file_routing_ids::validate_file_list_limit;
use betterlite_core::api::model_credentials::prepare_data_with_credentials;
use betterlite_models::controls::call_params::TrustedCredentials;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::errors;
use super::flow::{self, Failure, Flow, Start, TeamContext};
use super::ports::{FileReply, Operation, ReadCall};
use super::request::{self, Query};
use crate::pre_call::route_type::RouteType;

pub(super) async fn run<Catalog, Grants>(
    start: Start<'_, Catalog, Grants>,
    query: Query,
) -> Response
where
    Catalog: CredentialCatalog + Sync,
    Grants: ModelGrant<Catalog> + Sync,
{
    let mut flow = Flow {
        state: start.state,
        principal: start.caller.principal,
        auth: start.caller.auth,
        key: start.key,
        parts: start.parts,
        operation: Operation::List,
        data: JsonMap::new(),
        hidden: JsonMap::new(),
    };
    match list(&mut flow, &query, start.body).await {
        Ok(response) => response,
        Err(failure) => flow::refuse(&flow, failure).await,
    }
}

async fn list<Catalog, Grants>(
    flow: &mut Flow<'_, Catalog, Grants>,
    query: &Query,
    incoming: Body,
) -> Result<Response, Failure>
where
    Catalog: CredentialCatalog + Sync,
    Grants: ModelGrant<Catalog> + Sync,
{
    validate_file_list_limit(query.limit)
        .map_err(|error| Failure::Refused(errors::invalid_limit(error)))?;
    flow.absorb(incoming).await?;
    flow.pre_call(RouteType::ListFineTuningJobs).await?;

    let hints = request::model_hints(&flow.data, query, &flow.parts.headers);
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

    let routed_model = routing
        .use_model_routing
        .then(|| routing.model.clone())
        .flatten();
    let reply = if routing.use_model_routing && routing.credentials.is_some() {
        let credentials = routing.credentials.unwrap_or_default();
        let provider = flow::credentials_provider(&credentials).map_err(Failure::Refused)?;
        let trusted = prepare(flow, &credentials);
        read(flow, query, &provider, trusted).await?
    } else {
        match select_target(query.target_model_names.as_deref()) {
            TargetSelection::One(target) => {
                if flow.state.catalog.is_none() {
                    return Err(Failure::Refused(errors::router_not_initialized()));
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
                let provider =
                    flow::credentials_provider(&credentials).map_err(Failure::Refused)?;
                let trusted = prepare(flow, &credentials);
                read(flow, query, &provider, trusted).await?
            }
            TargetSelection::Many => {
                return Err(Failure::Refused(errors::target_names_not_single()));
            }
            TargetSelection::Missing => {
                // no managed files hook is registered, so the chain's miss resolves to openai
                let selected = flow.provider(None, query, None)?;
                let provider = selected.unwrap_or_else(|| String::from("openai"));
                let mut data = request::typed(&flow.data);
                apply_team_credentials(
                    &mut data,
                    flow.state.catalog.as_deref(),
                    flow.principal,
                    &provider,
                    &TeamContext::new().get(),
                )
                .map_err(|error| Failure::Refused(errors::team(error)))?;
                flow.data = request::untyped(&data);
                read(flow, query, &provider, None).await?
            }
        }
    };
    if let Some(model) = routed_model {
        flow::routed_debug(Operation::List, &model, None);
    }
    let Some(reply) = reply else {
        return Err(Failure::Refused(errors::provider_or_target_required()));
    };
    flow.hidden = reply.hidden;
    let mut body = flow::listed_response(&reply.answer);
    let replaced = flow
        .state
        .hooks
        .success(&mut flow.data, &body)
        .await
        .map_err(Failure::Refused)?;
    if let Some(replacement) = replaced {
        body = replacement;
        // the replacement carries only the default response_cost, so the header fields read empty
        flow.hidden = JsonMap::new();
    }
    flow.finish(&body)
}

// prepare_data_with_credentials for the two credential branches, which pass no file id
fn prepare<Catalog, Grants>(
    flow: &mut Flow<'_, Catalog, Grants>,
    credentials: &JsonObject,
) -> Option<TrustedCredentials> {
    let mut data = request::typed(&flow.data);
    let trusted = prepare_data_with_credentials(&mut data, credentials, None, true);
    flow.data = request::untyped(&data);
    trusted
}

async fn read<Catalog, Grants>(
    flow: &Flow<'_, Catalog, Grants>,
    query: &Query,
    provider: &str,
    trusted: Option<TrustedCredentials>,
) -> Result<Option<FileReply>, Failure> {
    let call = ReadCall {
        operation: Operation::List,
        file_id: String::new(),
        purpose: query.purpose.clone(),
        kwargs: request::read_kwargs(&flow.data, provider),
        trusted,
    };
    flow.state.sdk.read(&call).await.map_err(Failure::Refused)
}
