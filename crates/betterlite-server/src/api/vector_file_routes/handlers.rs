use std::future::{Future, ready};
use std::sync::Arc;

use axum::extract::{FromRequestParts, Path, Request, State};
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::file_credentials::catalog::CredentialCatalog;
use betterlite_core::api::file_credentials::routing::ModelGrant;
use betterlite_error::proxy_exception::ProxyException;
use http::request::Parts;

use super::failure::internal_error;
use super::list_flow;
use super::state::VectorFileRoutesState;
use crate::api::vector_file_resolution::Caller;
use crate::auth::auth_identity::AuthContext;
use crate::management_effects::wrapper::default_management_auth;
use crate::tracing_routes::router::unauthenticated;

// whether a read route answers the file metadata or its content download
#[derive(Clone, Copy)]
pub(super) enum ReadRoute {
    Retrieve,
    Content,
}

// the caller every attached-file route runs as, checked before the handler sees the request
pub(crate) struct Authenticated {
    identity: AuthContext,
    auth: UserAPIKeyAuth,
}

impl Authenticated {
    pub(crate) const fn caller(&self) -> Caller<'_> {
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

// /vector_stores/{vector_store_id}/files: query parameters over the path store id, then the list flow
pub(super) async fn list<Catalog, Grants>(
    State(state): State<Arc<VectorFileRoutesState<Catalog, Grants>>>,
    authenticated: Authenticated,
    Path(vector_store_id): Path<String>,
    request: Request,
) -> Response
where
    Catalog: CredentialCatalog<Error = ProxyException> + Send + Sync + 'static,
    Grants: ModelGrant<Catalog, Error = ProxyException> + Send + Sync + 'static,
{
    let caller = authenticated.caller();
    let (parts, _body) = request.into_parts();
    let data = list_flow::list_data(&vector_store_id, parts.uri.query());
    list_flow::run(state.as_ref(), &vector_store_id, data, &parts, &caller).await
}
