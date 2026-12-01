use std::sync::Arc;

use axum::extract::{Path, Request, State};
use axum::response::Response;
use betterlite_core::api::file_credentials::catalog::CredentialCatalog;
use betterlite_core::api::file_credentials::routing::ModelGrant;
use betterlite_error::proxy_exception::ProxyException;
use serde::Deserialize;

use super::flow::{MutationKind, MutationRequest, run};
use super::state::VectorFileMutationRoutesState;
use crate::api::vector_file_routes::handlers::Authenticated;

// The path params of both shapes: the collection names the store, the item names the file too
#[derive(Deserialize)]
pub(super) struct MutationPath {
    vector_store_id: String,
    #[serde(default)]
    file_id: Option<String>,
}

// All six attached-file mutations: the method and the matched path say which LiteLLM handler runs
pub(super) async fn mutation<Catalog, Grants>(
    State(state): State<Arc<VectorFileMutationRoutesState<Catalog, Grants>>>,
    authenticated: Authenticated,
    Path(path): Path<MutationPath>,
    request: Request,
) -> Response
where
    Catalog: CredentialCatalog<Error = ProxyException> + Send + Sync + 'static,
    Grants: ModelGrant<Catalog, Error = ProxyException> + Send + Sync + 'static,
{
    let caller = authenticated.caller();
    let kind = match (request.method().as_str(), path.file_id.is_some()) {
        ("DELETE", _has_file) => MutationKind::Delete,
        (_, true) => MutationKind::Update,
        (_, false) => MutationKind::Create,
    };
    let file_id = path.file_id.as_deref().unwrap_or_default();
    let (parts, body) = request.into_parts();
    let mutation = MutationRequest {
        kind,
        vector_store_id: &path.vector_store_id,
        file_id,
        parts: &parts,
        caller: &caller,
    };
    run(state.as_ref(), mutation, body).await
}
