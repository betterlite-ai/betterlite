mod acs;
mod error;
mod form;
mod tests;

use std::sync::Arc;

use axum::Router;
use axum::extract::{Request, State};
use axum::response::{IntoResponse as _, Response};
use axum::routing::post;
use betterlite_auth::saml_assertion::binding::SamlReplayCache;
use betterlite_auth::sso_mappings::repository::SsoSettingsRows;
use betterlite_config::saml_assertion::SamlAssertionPolicy;

use self::acs::Browser;
use crate::admin_setup::admin_ui_disabled;
use crate::oauth_callback::{Dashboard, Services};
use crate::saml_entrypoints::routes::disable_admin_ui;
use crate::saml_entrypoints::state::SamlEntrypointsState;
use crate::sso_return_targets::login_code::LoginCodeCache;

pub const SAML_CALLBACK_PATH: &str = "/sso/saml/callback";

pub struct AcsState<Rows, Redis, User, Sessions> {
    pub entry: SamlEntrypointsState,
    pub policy: SamlAssertionPolicy,
    // None without a database, which the callback answers before it reads the form
    pub services: Option<Arc<Services<Rows, Redis, User, Sessions>>>,
}

pub fn routes<Rows, Redis, User, Sessions>(state: AcsState<Rows, Redis, User, Sessions>) -> Router
where
    Rows: SsoSettingsRows + 'static,
    Redis: LoginCodeCache + 'static,
    User: LoginCodeCache + SamlReplayCache + 'static,
    Sessions: Dashboard + 'static,
{
    Router::new()
        .route(
            SAML_CALLBACK_PATH,
            post(callback::<Rows, Redis, User, Sessions>),
        )
        .with_state(Arc::new(state))
}

// ui_sso.saml_callback: the admin UI switch, then the database and the master key, before the form is read
async fn callback<Rows, Redis, User, Sessions>(
    State(state): State<Arc<AcsState<Rows, Redis, User, Sessions>>>,
    request: Request,
) -> Response
where
    Rows: SsoSettingsRows,
    Redis: LoginCodeCache,
    User: LoginCodeCache + SamlReplayCache,
    Sessions: Dashboard,
{
    if disable_admin_ui(&state.entry.environment) {
        return admin_ui_disabled();
    }
    let browser = Browser::read(&request, &state.entry);
    match acs::accept(&state, &browser, request).await {
        Ok(response) => response,
        Err(error) => error.into_response(),
    }
}
