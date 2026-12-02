use std::sync::Arc;

use axum::extract::{Extension, Path, Request, State};
use axum::response::Response;
use betterlite_core::api::file_content_route::content_file_id;
use betterlite_core::api::file_credentials::catalog::CredentialCatalog;
use betterlite_core::api::file_credentials::routing::ModelGrant;
use betterlite_error::proxy_exception::ProxyException;
use serde::Deserialize;
use tokio_util::task::TaskTracker;

use super::catalog::CredentialSecret;
use super::flow::{self, ContentRequest};
use super::state::FileContentState;
use crate::api::vector_file_routes::failure::detail_response;
use crate::api::vector_file_routes::handlers::Authenticated;
use crate::auth::auth_model_patterns::max_recurse_depth_for_request;
use crate::passthrough_route_helpers::body::read_failure;

#[derive(Deserialize)]
pub(super) struct ContentPath {
    #[serde(default)]
    provider: Option<String>,
    rest: String,
}

pub(super) async fn content<Catalog, Grants>(
    State(state): State<Arc<FileContentState<Catalog, Grants>>>,
    authenticated: Authenticated,
    Path(path): Path<ContentPath>,
    Extension(tasks): Extension<TaskTracker>,
    mut request: Request,
) -> Response
where
    Catalog: CredentialCatalog<Error = ProxyException> + CredentialSecret + Send + Sync + 'static,
    Grants: ModelGrant<Catalog, Error = ProxyException> + Send + Sync + 'static,
{
    let caller = authenticated.caller();
    let body =
        match super::body::request_json(&mut request, &state.request_body, &state.limits).await {
            Ok(body) => body,
            Err(error) => return read_failure(&error),
        };
    let Some(file_id) = content_file_id(&path.rest) else {
        return detail_response(404, "Not Found");
    };
    let max_recurse_depth = max_recurse_depth_for_request(&request);
    let (parts, _body) = request.into_parts();
    flow::run(
        state.as_ref(),
        &caller,
        ContentRequest {
            file_id,
            path_provider: path.provider.as_deref(),
            parts: &parts,
            body: &body,
            max_recurse_depth,
            tasks,
        },
    )
    .await
}
