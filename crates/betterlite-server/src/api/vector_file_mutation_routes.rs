mod body;
mod flow;
mod handlers;
pub mod state;

mod tests;

use std::sync::Arc;

use axum::Router;
use axum::routing::post;
use betterlite_core::api::file_credentials::catalog::CredentialCatalog;
use betterlite_core::api::file_credentials::routing::ModelGrant;
use betterlite_error::proxy_exception::ProxyException;

use self::handlers::mutation;
use self::state::VectorFileMutationRoutesState;

pub const CREATE_PATH: &str = "/vector_stores/{vector_store_id}/files";
pub const V1_CREATE_PATH: &str = "/v1/vector_stores/{vector_store_id}/files";
pub const ITEM_PATH: &str = "/vector_stores/{vector_store_id}/files/{file_id}";
pub const V1_ITEM_PATH: &str = "/v1/vector_stores/{vector_store_id}/files/{file_id}";

// POST creates on the collection and updates the item, DELETE removes it, on both prefixes
pub fn routes<Catalog, Grants>(state: Arc<VectorFileMutationRoutesState<Catalog, Grants>>) -> Router
where
    Catalog: CredentialCatalog<Error = ProxyException> + Send + Sync + 'static,
    Grants: ModelGrant<Catalog, Error = ProxyException> + Send + Sync + 'static,
{
    Router::new()
        .route(CREATE_PATH, post(mutation::<Catalog, Grants>))
        .route(V1_CREATE_PATH, post(mutation::<Catalog, Grants>))
        .route(
            ITEM_PATH,
            post(mutation::<Catalog, Grants>).delete(mutation::<Catalog, Grants>),
        )
        .route(
            V1_ITEM_PATH,
            post(mutation::<Catalog, Grants>).delete(mutation::<Catalog, Grants>),
        )
        .with_state(state)
}
