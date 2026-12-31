use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::Method;
use axum::http::header::{ALLOW, HeaderValue};
use axum::middleware::Next;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::auth_route_patterns::public_routes::check_configured_public_routes;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::route_match::canonical::decoded_route_path;
use betterlite_server_passthrough::passthrough_openai_routes::helpers::is_websocket_upgrade;
use tokio::sync::Notify;

use crate::api::vector_file_routes::failure::detail_response;
use crate::app::pass_through::{IntakeDone, within_intake};
use crate::auth::failures::stage_failure_response;
use crate::state::ServerState;
use crate::virtual_key_auth::authorize;

const ROUTE_METHODS: &str = "GET, POST, PUT, DELETE, PATCH";

// FastAPI routes keep the methods they list, so the HEAD that axum serves through a GET handler is refused before the handler runs
pub(super) async fn refuse_head(request: Request, next: Next) -> Response {
    if request.method() != Method::HEAD {
        return next.run(request).await;
    }
    let refusal = detail_response(405, "Method Not Allowed");
    ([(ALLOW, HeaderValue::from_static(ROUTE_METHODS))], refusal).into_response()
}

// the key auth stage skips a configured public route, while _user_api_key_auth_builder still runs its request checks and custom auth before the view-only identity; an upgrade always authenticates in the WebSocket stage
pub(super) async fn public_identity(
    State(state): State<Arc<ServerState>>,
    request: Request,
    next: Next,
) -> Response {
    let anonymous = request.extensions().get::<UserAPIKeyAuth>().is_none()
        && (request.method() != Method::GET || !is_websocket_upgrade(&request));
    let public_routes = &state.config.sections.auth_route_patterns.public_routes;
    let public = anonymous
        && decoded_route_path(request.uri().path())
            .is_some_and(|route| check_configured_public_routes(&route, Ok(public_routes)));
    if !public {
        return next.run(request).await;
    }
    let done = Notify::new();
    let master = state.config.general_settings.master_key.clone();
    let serving = async {
        let checked = Box::pin(authorize(
            Arc::clone(&state),
            master,
            request,
            stage_failure_response,
        ))
        .await;
        done.notify_one();
        match checked {
            Ok(authorized) => next.run(authorized).await,
            Err(denied) => *denied.response,
        }
    };
    within_intake(serving, &done).await
}

// user_api_key_auth reads the body before the route runs, so the intake deadline ends once the key auth stage hands the request on
pub(super) async fn end_intake(request: Request, next: Next) -> Response {
    if let Some(IntakeDone(done)) = request.extensions().get::<IntakeDone>() {
        done.notify_one();
    }
    next.run(request).await
}

// gemini_proxy_route reads the body inside its own key check, and the keyed routes read it in the key auth stage, so the deadline starts ahead of both
pub(super) async fn bounded_intake(mut request: Request, next: Next) -> Response {
    let done = Arc::new(Notify::new());
    request
        .extensions_mut()
        .insert(IntakeDone(Arc::clone(&done)));
    within_intake(next.run(request), &done).await
}
