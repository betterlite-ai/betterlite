pub mod backend;
pub mod diagnostic;
pub mod error;
pub mod projection;
mod status;
mod tests;

use self::diagnostic::CaptureDiagnostic;
use self::error::Error;
use self::projection::Claims;
use crate::sso_login_entry::oauth::LoginProvider;
use crate::sso_login_entry::response::detail;
use crate::sso_return_targets::callback::get_redirect_url_for_sso;
use async_trait::async_trait;
use axum::extract::{Request, State as AxumState};
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse as _, Response};
use axum::routing::get;
use axum::{Json, Router};
use betterlite_config::types::Config;
use betterlite_server_base::middleware::request_root_paths::get_request_root_path;
use betterlite_server_base::request_host::RequestHost;
use std::sync::Arc;

const NO_DATA: &str =
    "<h1>SSO Authentication Failed</h1><p>No data was returned from the SSO provider.</p>";

#[derive(Clone)]
pub struct State {
    pub config: Arc<Config>,
    pub flow: Arc<dyn DebugFlow>,
    pub diagnostic: Arc<dyn CaptureDiagnostic>,
    // B4172 owns the counter in the binary; B8770 supplies a reader of that shared state.
    pub row_count: Arc<dyn Fn() -> i64 + Send + Sync>,
}

#[async_trait]
pub trait DebugFlow: Send + Sync {
    async fn authorize(
        &self,
        request: Request,
        provider: LoginProvider,
        redirect: &str,
    ) -> Response;
    async fn callback(
        &self,
        request: Request,
        provider: LoginProvider,
        redirect: &str,
    ) -> Result<Option<Claims>, Error>;
}

pub fn routes(state: State) -> Router {
    Router::new()
        .route("/sso/get/ui_settings", get(status::ui_settings))
        .route("/sso/readiness", get(status::readiness))
        .route("/sso/debug/login", get(login))
        .route("/sso/debug/callback", get(callback))
        .with_state(state)
}

async fn login(AxumState(state): AxumState<State>, request: Request) -> Response {
    let settings = &state.config.sections.sso_status_debug;
    if !settings.debug_enabled {
        return detail(StatusCode::NOT_FOUND, "Not Found");
    }
    let Some(provider) = status::provider(&state.config) else {
        return Json(()).into_response();
    };
    let root = get_request_root_path(request.extensions(), "");
    let base = RequestHost::read(request.uri(), request.headers()).base_url(&root);
    let redirect = get_redirect_url_for_sso(
        settings.proxy_base_url.as_deref(),
        &base,
        &root,
        "sso/debug/callback",
        None,
    );
    state.flow.authorize(request, provider, &redirect).await
}

async fn callback(AxumState(state): AxumState<State>, request: Request) -> Response {
    let settings = &state.config.sections.sso_status_debug;
    if !settings.debug_enabled {
        return detail(StatusCode::NOT_FOUND, "Not Found");
    }
    let Some(provider) = status::provider(&state.config) else {
        return (StatusCode::BAD_REQUEST, Html(NO_DATA)).into_response();
    };
    let root = get_request_root_path(request.extensions(), "");
    let base = RequestHost::read(request.uri(), request.headers()).base_url(&root);
    let configured = settings.proxy_base_url.as_deref().unwrap_or(&base);
    let separator = if configured.ends_with('/') { "" } else { "/" };
    let redirect = format!("{configured}{separator}sso/debug/callback");
    match state.flow.callback(request, provider, &redirect).await {
        Ok(Some(claims)) => {
            state.diagnostic.check().await;
            match projection::render(claims) {
                Ok(html) => Html(html).into_response(),
                Err(error) => error.into_response(),
            }
        }
        Ok(None) => (StatusCode::BAD_REQUEST, Html(NO_DATA)).into_response(),
        Err(error) => error.into_response(),
    }
}
