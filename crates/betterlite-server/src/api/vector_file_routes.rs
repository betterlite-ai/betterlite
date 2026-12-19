pub(crate) mod failure;
pub(crate) mod handlers;
mod headers;
mod list_flow;
pub mod processing;
mod read_flow;
mod read_handler;
pub mod state;
pub(crate) mod support;

pub(crate) mod tests;

use std::sync::Arc;

use axum::Router;
use axum::extract::Extension;
use axum::routing::get;
use betterlite_core::api::file_credentials::catalog::CredentialCatalog;
use betterlite_core::api::file_credentials::routing::ModelGrant;
use betterlite_error::proxy_exception::ProxyException;

use self::handlers::ReadRoute;
use self::handlers::list;
use self::read_handler::read;
use self::state::VectorFileRoutesState;

pub const LIST_PATH: &str = "/vector_stores/{vector_store_id}/files";
pub const V1_LIST_PATH: &str = "/v1/vector_stores/{vector_store_id}/files";
pub const RETRIEVE_PATH: &str = "/vector_stores/{vector_store_id}/files/{file_id}";
pub const V1_RETRIEVE_PATH: &str = "/v1/vector_stores/{vector_store_id}/files/{file_id}";
pub const CONTENT_PATH: &str = "/vector_stores/{vector_store_id}/files/{file_id}/content";
pub const V1_CONTENT_PATH: &str = "/v1/vector_stores/{vector_store_id}/files/{file_id}/content";

// the six attached-file read aliases, unmounted: the auth stage and the app's router own the mount
pub fn routes<Catalog, Grants>(state: Arc<VectorFileRoutesState<Catalog, Grants>>) -> Router
where
    Catalog: CredentialCatalog<Error = ProxyException> + Send + Sync + 'static,
    Grants: ModelGrant<Catalog, Error = ProxyException> + Send + Sync + 'static,
{
    Router::new()
        .route(LIST_PATH, get(list::<Catalog, Grants>))
        .route(V1_LIST_PATH, get(list::<Catalog, Grants>))
        .route(
            RETRIEVE_PATH,
            get(read::<Catalog, Grants>).layer(Extension(ReadRoute::Retrieve)),
        )
        .route(
            V1_RETRIEVE_PATH,
            get(read::<Catalog, Grants>).layer(Extension(ReadRoute::Retrieve)),
        )
        .route(
            CONTENT_PATH,
            get(read::<Catalog, Grants>).layer(Extension(ReadRoute::Content)),
        )
        .route(
            V1_CONTENT_PATH,
            get(read::<Catalog, Grants>).layer(Extension(ReadRoute::Content)),
        )
        .with_state(state)
}
