use axum::response::Response;
use betterlite_core::api::file_credentials::catalog::CredentialCatalog;
use betterlite_core::api::file_credentials::routing::ModelGrant;
use betterlite_core::api::request_body::JsonObject as RequestBody;
use betterlite_core::api::vector_store_access::store::ManagedVectorStore;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use http::HeaderMap;
use http::request::Parts;

use super::failure::{
    detail_response, endpoint_access_response, exception_response, internal_error,
    resolution_response,
};
use super::headers::safe_download_headers;
use super::processing::{VectorFileCall, VectorFileReply};
use super::state::VectorFileRoutesState;
use super::support::{insert_provider, reply_response, request_facts};
use crate::api::vector_file_resolution::file_routing::unified_file_routing;
use crate::api::vector_file_resolution::provider_permissions::provider_and_index_permissions;
use crate::api::vector_file_resolution::response_ids::{FileResponse, restore_file_identifiers};
use crate::api::vector_file_resolution::store_overlay::apply_store_overlay;
use crate::api::vector_file_resolution::{Caller, RequestFacts, StoreDeps};
use crate::pre_call::route_type::RouteType;

// One of the two read routes: the path ids, the route type B004 logs, and whether the reply is a download
pub(super) struct ReadRequest<'read> {
    pub(super) vector_store_id: &'read str,
    pub(super) file_id: &'read str,
    pub(super) route_type: RouteType,
    pub(super) download: bool,
    pub(super) parts: &'read Parts,
    pub(super) caller: &'read Caller<'read>,
}

struct ReadContext<'context, Catalog, Grants> {
    state: &'context VectorFileRoutesState<Catalog, Grants>,
    request: ReadRequest<'context>,
}

pub(super) async fn run<Catalog, Grants>(
    state: &VectorFileRoutesState<Catalog, Grants>,
    request: ReadRequest<'_>,
) -> Response
where
    Catalog: CredentialCatalog<Error = ProxyException> + Sync,
    Grants: ModelGrant<Catalog, Error = ProxyException> + Sync,
{
    let context = ReadContext { state, request };
    let mut data = read_data(context.request.vector_store_id, context.request.file_id);
    let mut store = None;
    if let Some(response) = store_step(&context, &mut store).await {
        return response;
    }
    let body = RequestBody::new();
    let facts = request_facts(context.request.parts, &body);
    let mut original = None;
    if let Some(response) = file_step(&context, &mut data, &facts, &mut original).await {
        return response;
    }
    if let Some(response) = overlay_step(&context, &mut data, store.as_ref()) {
        return response;
    }
    if let Some(response) = provider_step(&context, &mut data, &facts) {
        return response;
    }
    let call = VectorFileCall {
        data: &data,
        request: context.request.parts,
        key: context.request.caller.auth,
        route_type: context.request.route_type,
        model: None,
        settings: &state.settings,
    };
    match state.processing.process(call).await {
        Ok(mut reply) => {
            restore_reply(&mut reply, original);
            let extra = download_headers(context.request.file_id, context.request.download);
            reply_response(reply, &extra)
        }
        Err(failure) => {
            let exception = state
                .processing
                .handle_exception(failure, &data, context.request.caller.auth)
                .await;
            exception_response(&exception)
        }
    }
}

// vector_store_file_retrieve and vector_store_file_content start from the two path ids and nothing else
fn read_data(vector_store_id: &str, file_id: &str) -> JsonObject {
    let mut data = JsonObject::new();
    data.insert(
        "vector_store_id".to_owned(),
        Json::Text(vector_store_id.to_owned()),
    );
    data.insert("file_id".to_owned(), Json::Text(file_id.to_owned()));
    data
}

async fn store_step<Catalog, Grants>(
    context: &ReadContext<'_, Catalog, Grants>,
    store: &mut Option<ManagedVectorStore>,
) -> Option<Response> {
    match context
        .state
        .store_access(context.request.vector_store_id, context.request.caller.auth)
        .await
    {
        Ok(found) => {
            *store = found;
            None
        }
        // B10014's store failure: both resolution arms answer 500, the policy keeps its own status and detail
        Err(error) => Some(detail_response(error.status(), &error.detail())),
    }
}

async fn file_step<Catalog, Grants>(
    context: &ReadContext<'_, Catalog, Grants>,
    data: &mut JsonObject,
    facts: &RequestFacts<'_>,
    original: &mut Option<String>,
) -> Option<Response>
where
    Catalog: CredentialCatalog<Error = ProxyException> + Sync,
    Grants: ModelGrant<Catalog, Error = ProxyException> + Sync,
{
    match unified_file_routing(
        data,
        context.request.file_id,
        facts,
        context.request.caller,
        &context.state.routing_deps(),
    )
    .await
    {
        Ok(found) => {
            *original = found;
            None
        }
        Err(error) => Some(resolution_response(&error)),
    }
}

fn overlay_step<Catalog, Grants>(
    context: &ReadContext<'_, Catalog, Grants>,
    data: &mut JsonObject,
    store: Option<&ManagedVectorStore>,
) -> Option<Response> {
    let deps = StoreDeps {
        managed_store: store.map(|found| &found.0),
        registry: context.state.registry.as_deref(),
        should_lookup_registry: false,
    };
    // the overlay's only failures are unreadable records, which the proxy answers as an unhandled 500
    if apply_store_overlay(data, context.request.vector_store_id, &deps).is_err() {
        return Some(internal_error());
    }
    None
}

fn provider_step<Catalog, Grants>(
    context: &ReadContext<'_, Catalog, Grants>,
    data: &mut JsonObject,
    facts: &RequestFacts<'_>,
) -> Option<Response> {
    let provider = match provider_and_index_permissions(
        data,
        context.request.vector_store_id,
        facts,
        context.request.caller,
        context.state.tables.as_ref(),
    ) {
        Ok(provider) => provider,
        Err(error) => return Some(endpoint_access_response(&error)),
    };
    insert_provider(data, provider);
    None
}

fn download_headers(file_id: &str, download: bool) -> HeaderMap {
    if download {
        return safe_download_headers(file_id);
    }
    HeaderMap::new()
}

// _replace_file_id_in_response over a dict reply, only when the request arrived as a managed id
fn restore_reply(reply: &mut VectorFileReply, original: Option<String>) {
    let Some(original) = original else {
        return;
    };
    let Json::Object(fields) = &mut reply.body else {
        return;
    };
    restore_file_identifiers(Some(FileResponse::Fields(fields)), &original);
}
