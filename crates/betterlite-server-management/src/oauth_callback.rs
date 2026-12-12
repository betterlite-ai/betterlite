mod error;
mod exchange;
mod tests;

use self::error::CallbackError;
use self::exchange::Verified;
use crate::sso_browser_session::policy::ProviderResult;
use crate::sso_browser_session::{BrowserSession, Callback};
use crate::sso_callback_input::groups::sso_jwt_handler;
use crate::sso_callback_input::query::decode_oauth_callback_query;
use crate::sso_identity_bridge::enrollment::InteractiveEnroller;
use crate::sso_login_entry::cookie::{OAUTH_STATE_COOKIE, SSO_STATE_COOKIE};
use crate::sso_login_entry::oauth::{LoginProvider, select_provider};
use crate::sso_login_entry::response::detail;
use crate::sso_login_entry::state::SsoLoginEntryState;
use crate::sso_pkce::verifier_cache::VerifierCache;
use crate::sso_return_targets::callback::get_redirect_url_for_sso;
use crate::sso_return_targets::cookie::{RETURN_TO_COOKIE, is_secure_request};
use crate::sso_return_targets::login_code::{LoginCodeCache, LoginCodeCaches};
use crate::sso_status_debug::backend::Backend;
use crate::user_management::{CreateEffects, CreateRun};
use axum::Router;
use axum::extract::{Request, State};
use axum::http::{StatusCode, header};
use axum::response::Response;
use axum::routing::get;
use betterlite_auth::sso_mappings::repository::SsoSettingsRows;
use betterlite_config::sso_identity_bridge::SsoIdentityBridgeSettings;
use betterlite_config::types::Config;
use betterlite_mcp::session_admission::cookie::session_token_cookie;
use betterlite_server_base::middleware::request_root_paths::get_request_root_path;
use betterlite_server_base::request_host::RequestHost;
use cookie::Cookie;
use std::sync::Arc;

pub trait Dashboard: Send + Sync {
    type Effects: CreateEffects;
    type Enroller: InteractiveEnroller + Sync;

    fn browser<'login>(
        &'login self,
        config: &'login Config,
        bridge: &'login SsoIdentityBridgeSettings,
    ) -> BrowserSession<'login, Self::Enroller>;
    fn create_run<'login>(&'login self, config: &'login Config)
    -> CreateRun<'login, Self::Effects>;
}

pub struct Services<Rows, Redis, User, Sessions> {
    pub config: Arc<Config>,
    pub providers: Arc<Backend<Rows, Redis, User>>,
    pub dashboard: Sessions,
}

// The host supplies one snapshot per exchange, or None when there is no database.
pub fn routes<Rows, Redis, User, Sessions, Load>(load: Load) -> Router
where
    Rows: SsoSettingsRows + 'static,
    Redis: VerifierCache + LoginCodeCache + 'static,
    User: VerifierCache + LoginCodeCache + 'static,
    Sessions: Dashboard + 'static,
    Load: Fn() -> Option<Arc<Services<Rows, Redis, User, Sessions>>> + Send + Sync + 'static,
{
    let callback = Services::<Rows, Redis, User, Sessions>::callback::<Load>;
    let unsupported = || async {
        (
            [(header::ALLOW, "GET")],
            detail(StatusCode::METHOD_NOT_ALLOWED, "Method Not Allowed"),
        )
    };
    Router::new()
        .route(
            "/sso/callback",
            get(callback).head(unsupported).fallback(unsupported),
        )
        .with_state(Arc::new(load))
}

impl<Rows, Redis, User, Sessions> Services<Rows, Redis, User, Sessions>
where
    Rows: SsoSettingsRows,
    Redis: VerifierCache + LoginCodeCache,
    User: VerifierCache + LoginCodeCache,
    Sessions: Dashboard,
{
    async fn callback<Load>(
        State(load): State<Arc<Load>>,
        request: Request,
    ) -> Result<Response, CallbackError>
    where
        Load: Fn() -> Option<Arc<Self>> + Send + Sync,
    {
        tracing::info!("Starting SSO callback");
        let query =
            decode_oauth_callback_query(request.uri().query().unwrap_or_default().as_bytes());
        if let Some(error) = query.error.filter(|value| !value.is_empty()) {
            tracing::warn!("SSO provider returned an OAuth error");
            let message = match query.error_description.filter(|value| !value.is_empty()) {
                Some(description) => {
                    format!("OAuth error: {error}, error_description: {description}")
                }
                None => format!("OAuth error: {error}"),
            };
            return Ok(detail(StatusCode::UNAUTHORIZED, &message));
        }
        let services = load().ok_or(CallbackError::Database)?;
        let handler = sso_jwt_handler(&services.config.sections.sso_callback_input);
        if services.config.general_settings.master_key.is_none() {
            return Err(CallbackError::MasterKey);
        }
        let login = &services.providers.login;
        let provider =
            select_provider(&login.settings.providers).ok_or(CallbackError::NoIdentity)?;
        let context = Context::read(&request, login, provider);
        let verified =
            exchange::verify(&services.providers, provider, &context, handler.as_ref()).await?;
        if query
            .state
            .is_some_and(|state| state.starts_with("litellm-session-token:"))
        {
            // B1614 installs the CLI session flow here after verification, before any dashboard writes.
            tracing::info!("CLI SSO callback detected");
            return Ok(detail(
                StatusCode::NOT_IMPLEMENTED,
                "the CLI SSO login is not installed",
            ));
        }
        services.issue(&context, &verified, provider).await
    }

    async fn issue(
        &self,
        context: &Context,
        verified: &Verified,
        provider: LoginProvider,
    ) -> Result<Response, CallbackError> {
        let settings = &self.providers.login.settings;
        let browser = self.dashboard.browser(&self.config, &settings.providers);
        let run = self.dashboard.create_run(&self.config);
        let input = Callback {
            result: match provider {
                LoginProvider::Google => ProviderResult::Plain(&verified.identity),
                LoginProvider::Microsoft | LoginProvider::Generic => {
                    ProviderResult::Custom(&verified.identity)
                }
            },
            generic_client_id: settings.providers.generic_client_id.as_deref(),
            access_claims: verified.access_claims.as_ref(),
            received: verified.received.as_ref(),
            subject: verified.microsoft.interactive_subject.as_ref(),
            assertion: verified.assertion.as_ref(),
            base_url: &context.base,
            root_path: &context.root,
            secure: context.secure,
            return_to: context.return_to.as_deref(),
            control_plane_url: settings.login_return.control_plane_url.as_deref(),
            now: run.settings.clocks.reset_now,
        };
        let caches = LoginCodeCaches {
            redis: self.providers.redis.as_ref(),
            user: &self.providers.user,
        };
        Box::pin(browser.issue(&run, &input, caches))
            .await
            .map_err(CallbackError::Session)
    }
}

struct Context {
    base: String,
    root: String,
    url: String,
    redirect: String,
    secure: bool,
    state_cookie: Option<String>,
    return_to: Option<String>,
}

impl Context {
    fn read(request: &Request, login: &SsoLoginEntryState, provider: LoginProvider) -> Self {
        let root = get_request_root_path(request.extensions(), "");
        let host = RequestHost::read(request.uri(), request.headers());
        let base = host.base_url(&root);
        let redirect = get_redirect_url_for_sso(
            login.custom_urls.proxy_base_url.as_deref(),
            &base,
            &root,
            "sso/callback",
            None,
        );
        let path = request
            .uri()
            .path_and_query()
            .map_or("/", |value| value.as_str());
        let state_name = match provider {
            LoginProvider::Generic if login.settings.pkce.use_pkce => OAUTH_STATE_COOKIE,
            LoginProvider::Generic | LoginProvider::Microsoft | LoginProvider::Google => {
                SSO_STATE_COOKIE
            }
        };
        Self {
            url: format!("{}://{}{path}", host.scheme, host.authority),
            base,
            root,
            redirect,
            secure: is_secure_request(request, &login.trusted_network),
            state_cookie: cookie(request, state_name),
            return_to: cookie(request, RETURN_TO_COOKIE),
        }
    }
}

fn cookie(request: &Request, name: &str) -> Option<String> {
    let raw = request.headers().get(header::COOKIE)?;
    let text: String = raw.as_bytes().iter().copied().map(char::from).collect();
    let selected = Cookie::split_parse(text.as_str())
        .filter_map(Result::ok)
        .filter(|pair| pair.name() == name)
        .last()?;
    // Give the shared Starlette unquoter only the selected value, isolated from any actual token cookie.
    session_token_cookie(Some(&format!("token={}", selected.value())))
}
