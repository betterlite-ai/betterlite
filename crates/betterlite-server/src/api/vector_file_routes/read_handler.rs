use std::sync::Arc;

use axum::extract::{Extension, Path, Request, State};
use axum::response::Response;
use betterlite_core::api::file_credentials::catalog::CredentialCatalog;
use betterlite_core::api::file_credentials::routing::ModelGrant;
use betterlite_error::proxy_exception::ProxyException;

use super::handlers::{Authenticated, ReadRoute};
use super::read_flow::{self, ReadRequest};
use super::state::VectorFileRoutesState;
use crate::pre_call::route_type::RouteType;

// /vector_stores/{vector_store_id}/files/{file_id}: the metadata read, and its /content alias as a download
pub(super) async fn read<Catalog, Grants>(
    State(state): State<Arc<VectorFileRoutesState<Catalog, Grants>>>,
    authenticated: Authenticated,
    Extension(route): Extension<ReadRoute>,
    Path((vector_store_id, file_id)): Path<(String, String)>,
    request: Request,
) -> Response
where
    Catalog: CredentialCatalog<Error = ProxyException> + Send + Sync + 'static,
    Grants: ModelGrant<Catalog, Error = ProxyException> + Send + Sync + 'static,
{
    let caller = authenticated.caller();
    let (parts, _body) = request.into_parts();
    let (route_type, download) = match route {
        ReadRoute::Retrieve => (RouteType::VectorStoreFileRetrieve, false),
        ReadRoute::Content => (RouteType::VectorStoreFileContent, true),
    };
    let read = ReadRequest {
        vector_store_id: &vector_store_id,
        file_id: &file_id,
        route_type,
        download,
        parts: &parts,
        caller: &caller,
    };
    read_flow::run(state.as_ref(), read).await
}
