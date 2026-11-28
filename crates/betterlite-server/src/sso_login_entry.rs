pub mod cookie;
pub mod oauth;
pub mod query;
pub mod response;
pub mod saml;
pub mod state;
pub mod verifier;

#[cfg(test)]
mod tests;

use axum::Router;
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse as _, Response};
use axum::routing::get;

use crate::admin_setup::{admin_ui_disabled, show_missing_vars_in_env};
use crate::login_form::{LoginForm, LoginPageOptions, should_hide_credentials_hint};
use crate::saml_entrypoints::error::internal_error;

use self::query::decode_sso_login_query;
use self::state::SsoLoginEntryState;

pub const LOGIN_PATH: &str = "/sso/key/generate";
const SSO_CALLBACK_ROUTE: &str = "sso/callback";
const CLI_SOURCE_IDENTIFIER: &str = "litellm-cli";
const CLI_NOT_INSTALLED_DETAIL: &str = "the CLI SSO login is not installed";

pub fn routes(state: SsoLoginEntryState) -> Router {
    Router::new()
        .route(LOGIN_PATH, get(login))
        .with_state(state)
}

// google_login: the UI and env gates, then the CLI and hook answers, then a provider, SAML, or the password form
async fn login(State(state): State<SsoLoginEntryState>, request: Request) -> Response {
    if state.settings.disable_admin_ui {
        return admin_ui_disabled();
    }
    if let Some(page) = show_missing_vars_in_env(state.availability) {
        return page;
    }
    let query = decode_sso_login_query(request.uri().query().unwrap_or_default().as_bytes());
    // B1613 puts the CLI flow check and the CLI state here in place of this answer
    if query.source.as_deref() == Some(CLI_SOURCE_IDENTIFIER) {
        return response::detail(StatusCode::NOT_IMPLEMENTED, CLI_NOT_INSTALLED_DETAIL);
    }
    if state.settings.custom_ui_sso_sign_in_handler {
        return internal_error();
    }
    if let Some(provider) = oauth::select_provider(&state.settings.providers) {
        return oauth::login(&state, &request, provider, query.return_to.as_deref()).await;
    }
    if state.settings.saml.is_configured() {
        return saml::login(&state, &request, query.return_to.as_deref()).await;
    }
    password_form(&state, &request, query.return_to.as_deref())
}

// build_ui_login_form behind HTMLResponse(200), with the shared return cookie so /login can resume the flow
fn password_form(
    state: &SsoLoginEntryState,
    request: &Request,
    return_to: Option<&str>,
) -> Response {
    let settings = &state.settings.login_form;
    let form = LoginForm::from_settings(settings);
    let options = LoginPageOptions {
        show_deprecation_banner: true,
        hide_default_credentials_hint: should_hide_credentials_hint(settings),
    };
    let page = Html(form.html(options)).into_response();
    cookie::with_return_to(page, state, request, return_to)
}
