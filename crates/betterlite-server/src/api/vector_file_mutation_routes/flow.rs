use axum::body::Body;
use axum::response::Response;
use betterlite_core::api::file_credentials::catalog::CredentialCatalog;
use betterlite_core::api::file_credentials::routing::ModelGrant;
use betterlite_core::api::request_body::JsonObject as RequestBody;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use http::HeaderMap;
use http::request::Parts;

use super::body;
use super::state::VectorFileMutationRoutesState;
use crate::api::vector_file_resolution::file_routing::unified_file_routing;
use crate::api::vector_file_resolution::provider_permissions::provider_and_index_permissions;
use crate::api::vector_file_resolution::store_overlay::apply_store_overlay;
use crate::api::vector_file_resolution::{Caller, RequestFacts, StoreDeps};
use crate::api::vector_file_routes::failure::{
    detail_response, endpoint_access_response, exception_response, internal_error,
    resolution_response,
};
use crate::api::vector_file_routes::processing::VectorFileCall;
use crate::api::vector_file_routes::support::{
    insert_provider, reply_response, request_facts, restore_reply,
};
use crate::pre_call::route_type::RouteType;

// Which LiteLLM mutation a request runs, and the route type B004 records for it
#[derive(Clone, Copy)]
pub(super) enum MutationKind {
    Create,
    Update,
    Delete,
}

impl MutationKind {
    const fn route_type(self) -> RouteType {
        match self {
            Self::Create => RouteType::VectorStoreFileCreate,
            Self::Update => RouteType::VectorStoreFileUpdate,
            Self::Delete => RouteType::VectorStoreFileDelete,
        }
    }
}

// One mutation: the path ids, the kind, and the caller every resolution step runs for
pub(super) struct MutationRequest<'request> {
    pub(super) kind: MutationKind,
    pub(super) vector_store_id: &'request str,
    pub(super) file_id: &'request str,
    pub(super) parts: &'request Parts,
    pub(super) caller: &'request Caller<'request>,
}

pub(super) async fn run<Catalog, Grants>(
    state: &VectorFileMutationRoutesState<Catalog, Grants>,
    request: MutationRequest<'_>,
    incoming: Body,
) -> Response
where
    Catalog: CredentialCatalog<Error = ProxyException> + Send + Sync,
    Grants: ModelGrant<Catalog, Error = ProxyException> + Send + Sync,
{
    let (mut data, body) = match prepare(state, &request, incoming).await {
        Ok(prepared) => prepared,
        Err(response) => return *response,
    };
    // access is checked on the path store id before any managed-id resolution reads it
    let store = match state
        .files
        .store_access(request.vector_store_id, request.caller.auth)
        .await
    {
        Ok(found) => found,
        Err(error) => return detail_response(error.status(), &error.detail()),
    };
    let facts = request_facts(request.parts, &body);
    let original = match route_file(state, &request, &mut data, &facts).await {
        Ok(found) => found,
        Err(response) => return *response,
    };
    let deps = StoreDeps {
        managed_store: store.as_ref().map(|found| &found.0),
        registry: state.files.registry.as_deref(),
        should_lookup_registry: false,
    };
    // the overlay's only failures are unreadable records, which the proxy answers as an unhandled 500
    if apply_store_overlay(&mut data, request.vector_store_id, &deps).is_err() {
        return internal_error();
    }
    let provider = match provider_and_index_permissions(
        &data,
        request.vector_store_id,
        &facts,
        request.caller,
        state.files.tables.as_ref(),
    ) {
        Ok(provider) => provider,
        Err(error) => return endpoint_access_response(&error),
    };
    insert_provider(&mut data, provider);
    run_processor(state, &request, &data, original).await
}

// B004's processing, then the managed-id restore and the reply headers
async fn run_processor<Catalog, Grants>(
    state: &VectorFileMutationRoutesState<Catalog, Grants>,
    request: &MutationRequest<'_>,
    data: &JsonObject,
    original: Option<String>,
) -> Response
where
    Catalog: CredentialCatalog<Error = ProxyException> + Send + Sync,
    Grants: ModelGrant<Catalog, Error = ProxyException> + Send + Sync,
{
    let call = VectorFileCall {
        data,
        request: request.parts,
        key: request.caller.auth,
        route_type: request.kind.route_type(),
        model: None,
        settings: &state.files.settings,
    };
    match state.files.processing.process(call).await {
        Ok(mut reply) => {
            restore_reply(&mut reply, original);
            reply_response(reply, &HeaderMap::new())
        }
        Err(failure) => {
            let exception = state
                .files
                .processing
                .handle_exception(failure, data, request.caller.auth)
                .await;
            exception_response(&exception)
        }
    }
}

// The path ids replace the body's; POST decodes the body, DELETE starts from the two path ids alone
async fn prepare<Catalog, Grants>(
    state: &VectorFileMutationRoutesState<Catalog, Grants>,
    request: &MutationRequest<'_>,
    incoming: Body,
) -> Result<(JsonObject, RequestBody), Box<Response>>
where
    Catalog: CredentialCatalog<Error = ProxyException> + Send + Sync,
    Grants: ModelGrant<Catalog, Error = ProxyException> + Send + Sync,
{
    if matches!(request.kind, MutationKind::Delete) {
        return Ok((
            path_data(request.vector_store_id, request.file_id),
            RequestBody::new(),
        ));
    }
    let body =
        match body::read_json(request.parts, incoming, &state.request_body, &state.limits).await {
            Ok(body) => body,
            Err(response) => return Err(response),
        };
    // the body's every key reaches the processor, nulls included
    let mut data = match serde_json::to_value(&body).and_then(serde_json::from_value::<JsonObject>)
    {
        Ok(data) => data,
        Err(_error) => return Err(Box::new(internal_error())),
    };
    data.insert(
        "vector_store_id".to_owned(),
        Json::Text(request.vector_store_id.to_owned()),
    );
    if matches!(request.kind, MutationKind::Update) {
        data.insert("file_id".to_owned(), Json::Text(request.file_id.to_owned()));
    }
    Ok((data, body))
}

fn path_data(vector_store_id: &str, file_id: &str) -> JsonObject {
    let ids = [("vector_store_id", vector_store_id), ("file_id", file_id)];
    ids.into_iter()
        .map(|(name, value)| (name.to_owned(), Json::Text(value.to_owned())))
        .collect()
}

// _update_request_data_with_managed_file_id: create only names a file through the body, update and delete through the path
async fn route_file<Catalog, Grants>(
    state: &VectorFileMutationRoutesState<Catalog, Grants>,
    request: &MutationRequest<'_>,
    data: &mut JsonObject,
    facts: &RequestFacts<'_>,
) -> Result<Option<String>, Box<Response>>
where
    Catalog: CredentialCatalog<Error = ProxyException> + Sync,
    Grants: ModelGrant<Catalog, Error = ProxyException> + Sync,
{
    let file_id: String = match request.kind {
        MutationKind::Create => match data.get("file_id") {
            Some(Json::Text(text)) => text.clone(),
            Some(
                Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_),
            ) => String::new(),
            None => return Ok(None),
        },
        MutationKind::Update | MutationKind::Delete => request.file_id.to_owned(),
    };
    unified_file_routing(
        data,
        &file_id,
        facts,
        request.caller,
        &state.files.routing_deps(),
    )
    .await
    .map_err(|error| Box::new(resolution_response(&error)))
}
