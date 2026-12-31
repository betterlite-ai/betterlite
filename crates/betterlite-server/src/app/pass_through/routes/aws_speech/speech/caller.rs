use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::Response;
use betterlite_auth::auth_admission::principal::{PrincipalRequest, resolve_request_principal};
use betterlite_auth::auth_key_validation::constructed_identity;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::user_roles::UserRole;

use crate::app::pass_through::IntakeDone;
use crate::app::pass_through::configured::answers::exception_response;
use crate::auth::auth_identity::AuthContext;
use crate::passthrough_route_factory::read_request_body;
use crate::saml_entrypoints::error::internal_error;
use crate::state::ServerState;

// user_api_key_auth's answer where the auth stage projected no caller, then the intake mark the admission layer waits for
pub async fn with_caller(
    State(server): State<Arc<ServerState>>,
    mut request: Request,
    next: Next,
) -> Response {
    if request.extensions().get::<AuthContext>().is_none() {
        let key = match request.extensions().get::<UserAPIKeyAuth>().cloned() {
            // no master key: the presented key as an internal user, unauthenticated
            Some(key) => key,
            None => match public_caller(&mut request).await {
                Ok(key) => key,
                Err(failure) => return *failure,
            },
        };
        let principal = resolve_request_principal(
            &PrincipalRequest {
                peer: None,
                scheme: request.uri().scheme_str().unwrap_or("http"),
                headers: request.headers(),
                trusted_proxy_ranges: server
                    .trusted_network
                    .settings
                    .trusted_proxy_ranges
                    .as_ref(),
            },
            &key,
        );
        request.extensions_mut().insert(AuthContext { principal });
    }
    if let Some(IntakeDone(done)) = request.extensions_mut().remove::<IntakeDone>() {
        done.notify_one();
    }
    next.run(request).await
}

// a configured public route skips key auth, so its upload is still live and its key is the view-only one
async fn public_caller(request: &mut Request) -> Result<UserAPIKeyAuth, Box<Response>> {
    let bytes = read_request_body(request)
        .await
        .map_err(|failure| Box::new(exception_response(&failure)))?;
    *request.body_mut() = Body::from(bytes);
    constructed_identity(None, Some(UserRole::InternalUserViewer), None).map_err(|error| {
        tracing::error!(error = %error, "the public route's view-only key could not be built");
        Box::new(internal_error())
    })
}
