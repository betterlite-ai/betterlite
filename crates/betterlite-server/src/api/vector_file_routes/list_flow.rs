use axum::response::Response;
use betterlite_core::api::file_credentials::catalog::CredentialCatalog;
use betterlite_core::api::file_credentials::routing::ModelGrant;
use betterlite_core::api::request_body::JsonObject as RequestBody;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use http::HeaderMap;
use http::request::Parts;

use super::failure::{
    detail_response, endpoint_access_response, exception_response, internal_error,
    resolution_response,
};
use super::processing::VectorFileCall;
use super::state::VectorFileRoutesState;
use super::support::{insert_provider, reply_response, request_facts};
use crate::api::vector_file_resolution::model_hint::{ModelHintStep, model_hint_precedence};
use crate::api::vector_file_resolution::provider_permissions::provider_and_index_permissions;
use crate::api::vector_file_resolution::store_overlay::apply_store_overlay;
use crate::api::vector_file_resolution::team_fallback::team_model_fallback;
use crate::api::vector_file_resolution::{Caller, RequestFacts, StoreDeps};
use crate::pre_call::route_type::RouteType;

// vector_store_file_list: dict(query_params) over the path id, then the path id put back on top
pub(super) fn list_data(vector_store_id: &str, query: Option<&str>) -> JsonObject {
    let mut data = JsonObject::new();
    data.insert(
        "vector_store_id".to_owned(),
        Json::Text(vector_store_id.to_owned()),
    );
    if let Some(query_text) = query {
        for (name, value) in form_urlencoded::parse(query_text.as_bytes()) {
            data.insert(name.into_owned(), Json::Text(value.into_owned()));
        }
    }
    data.insert(
        "vector_store_id".to_owned(),
        Json::Text(vector_store_id.to_owned()),
    );
    data
}

pub(super) async fn run<Catalog, Grants>(
    state: &VectorFileRoutesState<Catalog, Grants>,
    vector_store_id: &str,
    mut data: JsonObject,
    parts: &Parts,
    caller: &Caller<'_>,
) -> Response
where
    Catalog: CredentialCatalog<Error = ProxyException> + Send + Sync,
    Grants: ModelGrant<Catalog, Error = ProxyException> + Send + Sync,
{
    if let Some(response) = store_step(state, vector_store_id, &mut data, caller).await {
        return response;
    }
    let body = RequestBody::new();
    let facts = request_facts(parts, &body);
    if let Some(response) = hint_step(state, &mut data, &facts, caller).await {
        return response;
    }
    let provider = match provider_and_index_permissions(
        &data,
        vector_store_id,
        &facts,
        caller,
        state.tables.as_ref(),
    ) {
        Ok(provider) => provider,
        Err(error) => return endpoint_access_response(&error),
    };
    insert_provider(&mut data, provider);
    let call = VectorFileCall {
        data: &data,
        request: parts,
        key: caller.auth,
        route_type: RouteType::VectorStoreFileList,
        model: None,
        settings: &state.settings,
    };
    match state.processing.process(call).await {
        Ok(reply) => reply_response(reply, &HeaderMap::new()),
        Err(failure) => {
            let exception = state
                .processing
                .handle_exception(failure, &data, caller.auth)
                .await;
            exception_response(&exception)
        }
    }
}

// store access, then the managed store's own fields over the query data, with no registry lookup
async fn store_step<Catalog, Grants>(
    state: &VectorFileRoutesState<Catalog, Grants>,
    vector_store_id: &str,
    data: &mut JsonObject,
    caller: &Caller<'_>,
) -> Option<Response>
where
    Catalog: Send + Sync,
    Grants: Send + Sync,
{
    // B10014's store failure: both resolution arms answer 500, the policy keeps its own status and detail
    let store = match state.store_access(vector_store_id, caller.auth).await {
        Ok(store) => store,
        Err(error) => return Some(detail_response(error.status(), &error.detail())),
    };
    let deps = StoreDeps {
        managed_store: store.as_ref().map(|found| &found.0),
        registry: state.registry.as_deref(),
        should_lookup_registry: false,
    };
    // the overlay's only failures are unreadable records, which the proxy answers as an unhandled 500
    if apply_store_overlay(data, vector_store_id, &deps).is_err() {
        return Some(internal_error());
    }
    None
}

// the hint half, then the team fallback only when no hint credentials applied
async fn hint_step<Catalog, Grants>(
    state: &VectorFileRoutesState<Catalog, Grants>,
    data: &mut JsonObject,
    facts: &RequestFacts<'_>,
    caller: &Caller<'_>,
) -> Option<Response>
where
    Catalog: CredentialCatalog<Error = ProxyException> + Sync,
    Grants: ModelGrant<Catalog, Error = ProxyException> + Sync,
{
    let deps = state.routing_deps();
    match model_hint_precedence(data, facts, Some(caller), &deps).await {
        Ok(ModelHintStep::FallbackRequired) => team_model_fallback(data, Some(caller), &deps)
            .await
            .err()
            .map(|error| resolution_response(&error)),
        Ok(ModelHintStep::Bypassed | ModelHintStep::CredentialsApplied) => None,
        Err(error) => Some(resolution_response(&error)),
    }
}
