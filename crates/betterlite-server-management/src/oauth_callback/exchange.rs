use super::Context;
use super::error::CallbackError;
use crate::generic_sso_callback::{
    GenericSsoCallback, GenericSsoConfig, SsoExchangeResult, get_generic_sso_response,
};
use crate::google_sso::{
    GoogleCallback, GoogleSsoConfig, GoogleSsoResponse, get_google_callback_response,
};
use crate::microsoft_group_sync::defaults::TeamDefaults;
use crate::microsoft_group_sync::service::GraphSync;
use crate::microsoft_login::{LoginConfig, LoginContext, LoginResponse, microsoft_callback};
use crate::sso_login_entry::oauth::LoginProvider;
use crate::sso_login_entry::state::SsoLoginEntryState;
use crate::sso_pkce::verifier_cache::{PkceCaches, VerifierCache};
use crate::sso_status_debug::backend::Backend;
use betterlite_auth::jwt_claims::TypedValue;
use betterlite_auth::jwt_claims::handler::JwtHandler;
use betterlite_auth::oauth_client::exchange::CallbackRequest;
use betterlite_auth::sso_mappings::repository::SsoSettingsRows;
use betterlite_auth::sso_types::identity::OpenIdIdentity;
use betterlite_mcp::sso_assertions::assertion::SsoIdentityAssertion;

pub(super) struct Verified {
    pub(super) identity: Box<OpenIdIdentity>,
    pub(super) microsoft: LoginContext,
    pub(super) received: Option<TypedValue>,
    pub(super) access_claims: Option<TypedValue>,
    pub(super) assertion: Option<SsoIdentityAssertion>,
}

pub(super) async fn verify<Rows, Redis, User>(
    backend: &Backend<Rows, Redis, User>,
    provider: LoginProvider,
    context: &Context,
    groups: Option<&JwtHandler>,
) -> Result<Verified, CallbackError>
where
    Rows: SsoSettingsRows,
    Redis: VerifierCache,
    User: VerifierCache,
{
    let mut microsoft = LoginContext::default();
    let identity = match provider {
        LoginProvider::Google => google(&backend.login, context).await?,
        LoginProvider::Microsoft => microsoft_login(backend, context, &mut microsoft).await?,
        LoginProvider::Generic => {
            let config = context.generic_config(backend, groups)?;
            let callback = GenericSsoCallback {
                url: &context.url,
                sso_state_cookie: context.state_cookie.as_deref(),
            };
            let caches = PkceCaches {
                redis: backend.redis.as_ref(),
                user: &backend.user,
            };
            let result = get_generic_sso_response(
                &backend.login.transport,
                &callback,
                &config,
                &backend.rows,
                &caches,
            )
            .await?;
            return Ok(Verified::from(result));
        }
    };
    Ok(Verified {
        identity,
        microsoft,
        received: None,
        access_claims: None,
        assertion: None,
    })
}

async fn google(
    login: &SsoLoginEntryState,
    context: &Context,
) -> Result<Box<OpenIdIdentity>, CallbackError> {
    let settings = &login.settings;
    let config = GoogleSsoConfig {
        client_id: settings
            .providers
            .google_client_id
            .clone()
            .ok_or(CallbackError::NoIdentity)?,
        redirect_url: context.redirect.clone(),
        client_secret: settings.google.client_secret.clone(),
        discovery_url: login.google.discovery_url.clone(),
        allow_insecure_http: login.google.allow_insecure_http,
    };
    let callback = GoogleCallback {
        url: &context.url,
        sso_state_cookie: context.state_cookie.as_deref(),
    };
    match get_google_callback_response(&login.transport, &config, &callback, false).await? {
        GoogleSsoResponse::Converted(identity) => Ok(identity),
        GoogleSsoResponse::Raw(_) => Err(CallbackError::NoIdentity),
    }
}

async fn microsoft_login<Rows, Redis, User>(
    backend: &Backend<Rows, Redis, User>,
    context: &Context,
    subject: &mut LoginContext,
) -> Result<Box<OpenIdIdentity>, CallbackError>
where
    Rows: Sync,
    Redis: Sync,
    User: Sync,
{
    let settings = &backend.login.settings;
    let graph = GraphSync {
        settings: &backend.graph,
        defaults: backend
            .graph
            .default_team_params
            .as_ref()
            .map(TeamDefaults::Dictionary),
        teams: backend.teams.as_ref(),
        transport: &backend.login.transport,
    };
    let config = LoginConfig {
        sso: &settings.microsoft,
        attributes: &backend.microsoft,
        client_id: settings
            .providers
            .microsoft_client_id
            .as_deref()
            .ok_or(CallbackError::NoIdentity)?,
        redirect_url: &context.redirect,
    };
    let callback = CallbackRequest {
        url: &context.url,
        sso_state_cookie: context.state_cookie.as_deref(),
    };
    match microsoft_callback(&graph, &config, callback, subject, false).await? {
        LoginResponse::Converted(identity) => Ok(identity),
        LoginResponse::Raw(_) => Err(CallbackError::NoIdentity),
    }
}

impl Context {
    fn generic_config<'login, Rows, Redis, User>(
        &'login self,
        backend: &'login Backend<Rows, Redis, User>,
        groups: Option<&'login JwtHandler>,
    ) -> Result<GenericSsoConfig<'login>, CallbackError> {
        let settings = &backend.login.settings;
        let client_id = settings
            .providers
            .generic_client_id
            .as_deref()
            .ok_or(CallbackError::NoIdentity)?;
        Ok(GenericSsoConfig {
            client_id,
            sources: &settings.mappings,
            pkce: &settings.pkce,
            redirect_url: &self.redirect,
            callback_settings: &backend.callback_settings,
            jwt_handler: &backend.jwt,
            sso_jwt_handler: groups,
            attributes: &backend.attributes,
        })
    }
}

impl From<SsoExchangeResult> for Verified {
    fn from(result: SsoExchangeResult) -> Self {
        let received = TypedValue {
            json: result
                .received_response
                .into_iter()
                .map(|(name, claim)| (name, claim.json))
                .collect(),
        };
        Self {
            identity: Box::new(result.identity),
            microsoft: LoginContext::default(),
            received: Some(received),
            access_claims: result.access_token_payload,
            assertion: result.sso_assertion,
        }
    }
}
