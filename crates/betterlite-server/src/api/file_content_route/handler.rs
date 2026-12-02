use std::future::{Future, ready};
use std::sync::Arc;

use axum::extract::{FromRequestParts, Path, Request, State};
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::file_content_route::content_file_id;
use betterlite_core::api::file_credentials::catalog::CredentialCatalog;
use betterlite_core::api::file_credentials::routing::ModelGrant;
use betterlite_error::proxy_exception::ProxyException;
use http::request::Parts;
use serde::Deserialize;

use super::flow::{self, ContentRequest};
use super::state::{Caller, FileContentState};
use crate::api::vector_file_routes::failure::{detail_response, internal_error};
use crate::auth::auth_identity::AuthContext;
use crate::management_effects::wrapper::default_management_auth;
use crate::passthrough_route_helpers::body::read_failure;
use crate::tracing_routes::router::unauthenticated;

// the caller every content route runs as, checked before the body is read
pub(super) struct Authenticated {
    identity: AuthContext,
    auth: UserAPIKeyAuth,
}

impl Authenticated {
    fn caller(&self) -> Caller<'_> {
        Caller {
            principal: &self.identity.principal,
            auth: &self.auth,
        }
    }
}

impl<S> FromRequestParts<S> for Authenticated
where
    S: Send + Sync,
{
    type Rejection = Response;

    fn from_request_parts(
        parts: &mut Parts,
        _state: &S,
    ) -> impl Future<Output = Result<Self, Self::Rejection>> + Send {
        let Some(identity) = parts.extensions.get::<AuthContext>().cloned() else {
            return ready(Err(unauthenticated()));
        };
        let Some(auth) = default_management_auth(identity.principal.source_key.0.as_ref()).ok()
        else {
            return ready(Err(internal_error()));
        };
        ready(Ok(Self { identity, auth }))
    }
}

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
    let (parts, _body) = request.into_parts();
    flow::run(
        state.as_ref(),
        &caller,
        ContentRequest {
            file_id,
            path_provider: path.provider.as_deref(),
            parts: &parts,
            body: &body,
        },
    )
    .await
}
