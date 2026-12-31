use std::collections::BTreeMap;
use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::Method;
use axum::http::header::{ALLOW, HeaderValue};
use axum::middleware::Next;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::auth_route_patterns::public_routes::check_configured_public_routes;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::route_match::canonical::decoded_route_path;
use betterlite_auth::user_roles::UserRole;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_server_passthrough::passthrough_openai_routes::helpers::is_websocket_upgrade;
use tokio::sync::Notify;

use crate::api::vector_file_routes::failure::detail_response;
use crate::app::pass_through::{IntakeDone, within_intake};

const ROUTE_METHODS: &str = "GET, POST, PUT, DELETE, PATCH";

// FastAPI routes keep the methods they list, so the HEAD that axum serves through a GET handler is refused before the handler runs
pub(super) async fn refuse_head(request: Request, next: Next) -> Response {
    if request.method() != Method::HEAD {
        return next.run(request).await;
    }
    let refusal = detail_response(405, "Method Not Allowed");
    ([(ALLOW, HeaderValue::from_static(ROUTE_METHODS))], refusal).into_response()
}

// _user_api_key_auth_builder answers a configured public route with a view-only identity; an upgrade always authenticates in the WebSocket stage
pub(super) async fn public_identity(
    State(public_routes): State<Arc<Vec<String>>>,
    mut request: Request,
    next: Next,
) -> Response {
    let anonymous = request.extensions().get::<UserAPIKeyAuth>().is_none()
        && (request.method() != Method::GET || !is_websocket_upgrade(&request));
    let public = anonymous
        && decoded_route_path(request.uri().path()).is_some_and(|route| {
            check_configured_public_routes(&route, Ok(public_routes.as_slice()))
        });
    if public {
        let role = JsonData::String(UserRole::InternalUserViewer.to_string());
        let fields = BTreeMap::from([("user_role".to_owned(), role)]);
        match UserAPIKeyAuth::construct(AuthInput::Dict(fields)) {
            Ok(viewer) => {
                request.extensions_mut().insert(viewer);
            }
            Err(error) => tracing::error!(%error, "the view-only identity could not be built"),
        }
    }
    next.run(request).await
}

// gemini_proxy_route reads the body inside its own key check, so the intake deadline ends once that check returns
pub(super) async fn bounded_intake(mut request: Request, next: Next) -> Response {
    let done = Arc::new(Notify::new());
    request
        .extensions_mut()
        .insert(IntakeDone(Arc::clone(&done)));
    within_intake(next.run(request), &done).await
}
