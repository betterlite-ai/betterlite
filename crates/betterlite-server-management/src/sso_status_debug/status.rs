use super::State;
use crate::sso_login_entry::oauth::LoginProvider;
use crate::sso_login_entry::response::oauth_shape;
use axum::Json;
use axum::extract::{Request, State as AxumState};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::auth_context_sources::sso::{SsoConfiguration, has_user_setup_sso};
use betterlite_auth::oauth_client::error::OAuthErrorResponse;
use betterlite_config::types::Config;
use betterlite_error::proxy_error_types::ProxyErrorTypes;
use betterlite_server_base::auth_context::AuthContext;
use serde::Serialize;

#[derive(Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
struct UiSettings<'settings> {
    proxy_base_url: &'settings Option<String>,
    proxy_logout_url: &'settings Option<String>,
    litellm_ui_api_doc_base_url: &'settings Option<String>,
    default_team_disabled: &'settings bool,
    sso_enabled: bool,
    num_spend_logs_rows: i64,
    disable_expensive_db_queries: bool,
}

// The shared authentication middleware installs AuthContext; these handlers also fail closed in isolation.
fn require_auth(request: &Request) -> Option<Response> {
    if request.extensions().get::<AuthContext>().is_some() {
        return None;
    }
    Some(oauth_shape(
        OAuthErrorResponse {
            status: 401,
            error_type: ProxyErrorTypes::AuthError,
            param: None,
            code: "401",
        },
        "Authentication required",
    ))
}

pub(super) async fn ui_settings(AxumState(state): AxumState<State>, request: Request) -> Response {
    if let Some(response) = require_auth(&request) {
        return response;
    }
    let settings = &state.config.sections.sso_status_debug;
    let sso = SsoConfiguration::from(&state.config.sections.auth_context_sources);
    let count = (state.row_count)();
    Json(UiSettings {
        proxy_base_url: &settings.proxy_base_url,
        proxy_logout_url: &settings.logout_url,
        litellm_ui_api_doc_base_url: &settings.api_doc_base_url,
        default_team_disabled: &settings.default_team_disabled,
        sso_enabled: has_user_setup_sso(&sso),
        num_spend_logs_rows: count,
        disable_expensive_db_queries: count > settings.max_spendlog_rows,
    })
    .into_response()
}

#[derive(Serialize)]
struct Readiness {
    status: &'static str,
    sso_configured: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    provider: Option<&'static str>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    missing_environment_variables: Vec<&'static str>,
    message: String,
}

#[derive(Serialize)]
struct Unready {
    detail: Readiness,
}

pub(super) const fn provider(config: &Config) -> Option<LoginProvider> {
    let sources = &config.sections.auth_context_sources;
    if sources.google_client_id.is_some() {
        Some(LoginProvider::Google)
    } else if sources.microsoft_client_id.is_some() {
        Some(LoginProvider::Microsoft)
    } else if sources.generic_client_id.is_some() {
        Some(LoginProvider::Generic)
    } else {
        None
    }
}

pub(super) async fn readiness(AxumState(state): AxumState<State>, request: Request) -> Response {
    if let Some(response) = require_auth(&request) {
        return response;
    }
    let Some(selected) = provider(&state.config) else {
        return Json(Readiness {
            status: "healthy",
            sso_configured: false,
            provider: None,
            missing_environment_variables: Vec::new(),
            message: "No SSO provider configured".to_owned(),
        })
        .into_response();
    };
    readiness_response(&state.config, selected)
}

fn readiness_response(config: &Config, selected: LoginProvider) -> Response {
    let (name, title) = match selected {
        LoginProvider::Google => ("google", "Google"),
        LoginProvider::Microsoft => ("microsoft", "Microsoft"),
        LoginProvider::Generic => ("generic", "Generic"),
    };
    let missing = missing_variables(config, selected);
    let healthy = missing.is_empty();
    let message = if healthy {
        format!("{title} SSO is properly configured")
    } else {
        format!(
            "{title} SSO is configured but missing required environment variables: {}",
            missing.join(", ")
        )
    };
    let body = Readiness {
        status: if healthy { "healthy" } else { "unhealthy" },
        sso_configured: true,
        provider: Some(name),
        missing_environment_variables: missing,
        message,
    };
    if healthy {
        Json(body).into_response()
    } else {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(Unready { detail: body }),
        )
            .into_response()
    }
}

fn missing_variables(config: &Config, selected: LoginProvider) -> Vec<&'static str> {
    let sources = &config.sections.auth_context_sources;
    let microsoft = &config.sections.microsoft_sso;
    let required = match selected {
        LoginProvider::Google => vec![(
            "GOOGLE_CLIENT_SECRET",
            sources.google_client_secret.is_some(),
        )],
        LoginProvider::Microsoft => vec![
            ("MICROSOFT_CLIENT_SECRET", microsoft.client_secret.is_some()),
            ("MICROSOFT_TENANT", microsoft.tenant.is_some()),
        ],
        LoginProvider::Generic => vec![
            (
                "GENERIC_CLIENT_SECRET",
                sources.generic_client_secret.is_some(),
            ),
            (
                "GENERIC_AUTHORIZATION_ENDPOINT",
                sources.generic_authorization_endpoint.is_some(),
            ),
            (
                "GENERIC_TOKEN_ENDPOINT",
                sources.generic_token_endpoint.is_some(),
            ),
            (
                "GENERIC_USERINFO_ENDPOINT",
                sources.generic_userinfo_endpoint.is_some(),
            ),
        ],
    };
    required
        .into_iter()
        .filter_map(|(name, present)| if present { None } else { Some(name) })
        .collect()
}
