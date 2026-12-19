use super::{Backend, Exchange};
use crate::generic_sso_callback::GenericSsoConfig;
use crate::google_sso::GoogleSsoConfig;
use crate::microsoft_login::LoginConfig;
use crate::sso_login_entry::oauth::LoginProvider;
use betterlite_auth::jwt_claims::handler::JwtHandler;

pub(super) enum Prepared<'config> {
    Raw(RawConfig<'config>),
    Generic(GenericSsoConfig<'config>),
}

pub(super) enum RawConfig<'config> {
    Google(GoogleSsoConfig),
    Microsoft(LoginConfig<'config>),
}

pub(super) fn prepare<'config, Rows, Redis, User>(
    backend: &'config Backend<Rows, Redis, User>,
    provider: LoginProvider,
    exchange: &Exchange<'config>,
    handler: Option<&'config JwtHandler>,
) -> Prepared<'config> {
    match provider {
        LoginProvider::Google => Prepared::Raw(RawConfig::Google(GoogleSsoConfig {
            client_id: exchange.client_id.to_owned(),
            redirect_url: exchange.redirect.to_owned(),
            client_secret: backend.login.settings.google.client_secret.clone(),
            discovery_url: backend.login.google.discovery_url.clone(),
            allow_insecure_http: backend.login.google.allow_insecure_http,
        })),
        LoginProvider::Microsoft => Prepared::Raw(RawConfig::Microsoft(LoginConfig {
            sso: &backend.login.settings.microsoft,
            attributes: &backend.microsoft,
            client_id: exchange.client_id,
            redirect_url: exchange.redirect,
        })),
        LoginProvider::Generic => Prepared::Generic(GenericSsoConfig {
            client_id: exchange.client_id,
            redirect_url: exchange.redirect,
            sources: &backend.login.settings.mappings,
            pkce: &backend.login.settings.pkce,
            callback_settings: &backend.callback_settings,
            attributes: &backend.attributes,
            jwt_handler: &backend.jwt,
            sso_jwt_handler: handler,
        }),
    }
}
