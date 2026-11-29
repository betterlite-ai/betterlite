use std::sync::Arc;

use axum::extract::{Extension, Path, Request, State};
use axum::response::Response;
use betterlite_core::api::file_credentials::catalog::CredentialCatalog;
use betterlite_core::api::file_credentials::routing::ModelGrant;
use betterlite_error::proxy_exception::ProxyException;

use super::failure::internal_error;
use super::list_flow;
use super::read_flow::{self, ReadRequest};
use super::state::VectorFileRoutesState;
use crate::api::vector_file_resolution::Caller;
use crate::auth::auth_identity::AuthContext;
use crate::management_effects::wrapper::default_management_auth;
use crate::pre_call::route_type::RouteType;
use crate::tracing_routes::router::unauthenticated;

// /vector_stores/{vector_store_id}/files: query parameters over the path store id, then the list flow
pub(super) async fn list<Catalog, Grants>(
    State(state): State<Arc<VectorFileRoutesState<Catalog, Grants>>>,
    caller: Option<Extension<AuthContext>>,
    Path(vector_store_id): Path<String>,
    request: Request,
) -> Response
where
    Catalog: CredentialCatalog<Error = ProxyException> + Send + Sync + 'static,
    Grants: ModelGrant<Catalog, Error = ProxyException> + Send + Sync + 'static,
{
    let Some(Extension(identity)) = caller else {
        return unauthenticated();
    };
    let Some(auth) = default_management_auth(identity.principal.source_key.0.as_ref()).ok() else {
        return internal_error();
    };
    let caller = Caller {
        principal: &identity.principal,
        auth: &auth,
    };
    let (parts, _body) = request.into_parts();
    let data = list_flow::list_data(&vector_store_id, parts.uri.query());
    list_flow::run(state.as_ref(), &vector_store_id, data, &parts, &caller).await
}

// /vector_stores/{vector_store_id}/files/{file_id}
pub(super) async fn retrieve<Catalog, Grants>(
    State(state): State<Arc<VectorFileRoutesState<Catalog, Grants>>>,
    caller: Option<Extension<AuthContext>>,
    Path((vector_store_id, file_id)): Path<(String, String)>,
    request: Request,
) -> Response
where
    Catalog: CredentialCatalog<Error = ProxyException> + Send + Sync + 'static,
    Grants: ModelGrant<Catalog, Error = ProxyException> + Send + Sync + 'static,
{
    let Some(Extension(identity)) = caller else {
        return unauthenticated();
    };
    let Some(auth) = default_management_auth(identity.principal.source_key.0.as_ref()).ok() else {
        return internal_error();
    };
    let caller = Caller {
        principal: &identity.principal,
        auth: &auth,
    };
    let (parts, _body) = request.into_parts();
    let read = ReadRequest {
        vector_store_id: &vector_store_id,
        file_id: &file_id,
        route_type: RouteType::VectorStoreFileRetrieve,
        download: false,
        parts: &parts,
        caller: &caller,
    };
    read_flow::run(state.as_ref(), read).await
}

// /vector_stores/{vector_store_id}/files/{file_id}/content: the same read, answered as a download
pub(super) async fn content<Catalog, Grants>(
    State(state): State<Arc<VectorFileRoutesState<Catalog, Grants>>>,
    caller: Option<Extension<AuthContext>>,
    Path((vector_store_id, file_id)): Path<(String, String)>,
    request: Request,
) -> Response
where
    Catalog: CredentialCatalog<Error = ProxyException> + Send + Sync + 'static,
    Grants: ModelGrant<Catalog, Error = ProxyException> + Send + Sync + 'static,
{
    let Some(Extension(identity)) = caller else {
        return unauthenticated();
    };
    let Some(auth) = default_management_auth(identity.principal.source_key.0.as_ref()).ok() else {
        return internal_error();
    };
    let caller = Caller {
        principal: &identity.principal,
        auth: &auth,
    };
    let (parts, _body) = request.into_parts();
    let read = ReadRequest {
        vector_store_id: &vector_store_id,
        file_id: &file_id,
        route_type: RouteType::VectorStoreFileContent,
        download: true,
        parts: &parts,
        caller: &caller,
    };
    read_flow::run(state.as_ref(), read).await
}
