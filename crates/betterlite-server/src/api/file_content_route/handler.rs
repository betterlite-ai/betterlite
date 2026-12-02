use std::sync::Arc;

use axum::extract::{Path, Request, State};
use axum::response::Response;
use betterlite_core::api::file_content_route::content_file_id;
use betterlite_core::api::file_credentials::catalog::CredentialCatalog;
use betterlite_core::api::file_credentials::routing::ModelGrant;
use betterlite_error::proxy_exception::ProxyException;
use serde::Deserialize;

use super::flow::{self, ContentRequest};
use super::state::FileContentState;
use crate::api::vector_file_routes::failure::detail_response;
use crate::api::vector_file_routes::handlers::Authenticated;
use crate::auth::auth_model_patterns::max_recurse_depth_for_request;
use crate::passthrough_route_helpers::body::read_failure;

// the matched path: the provider alias when the route has one, and the id ending in /content
#[derive(Deserialize)]
pub(super) struct ContentPath {
    #[serde(default)]
    provider: Option<String>,
    rest: String,
}

// /{provider}/v1/files/{file_id:path}/content and its two aliases share this handler
pub(super) async fn content<Catalog, Grants>(
    State(state): State<Arc<FileContentState<Catalog, Grants>>>,
    authenticated: Authenticated,
    Path(path): Path<ContentPath>,
    mut request: Request,
) -> Response
where
    Catalog: CredentialCatalog<Error = ProxyException> + Send + Sync + 'static,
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
        },
    )
    .await
}
