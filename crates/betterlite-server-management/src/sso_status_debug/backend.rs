use self::configuration::{Prepared, prepare};
use super::{DebugFlow, error::SsoDebugError, projection::Claims};

mod configuration;
mod raw;
use crate::generic_sso_callback::{
    GenericSsoCallback, SsoExchangeResult, get_generic_sso_response,
};
use crate::microsoft_group_sync::teams::SsoTeamService;
use crate::sso_callback_input::{groups::sso_jwt_handler, query::decode_oauth_callback_query};
use crate::sso_login_entry::cookie::{OAUTH_STATE_COOKIE, SSO_STATE_COOKIE};
use crate::sso_login_entry::oauth::{LoginProvider, authorize};
use crate::sso_login_entry::state::SsoLoginEntryState;
use crate::sso_pkce::verifier_cache::{PkceCaches, VerifierCache};
use crate::sso_return_targets::cookie::{is_secure_request, quoted_cookie_value};
use async_trait::async_trait;
use axum::extract::Request;
use axum::http::header;
use axum::response::Response;
use betterlite_auth::jwt_claims::handler::JwtHandler;
use betterlite_auth::oauth_client::exchange::CallbackRequest;
use betterlite_auth::sso_mappings::repository::SsoSettingsRows;
use betterlite_config::generic_sso_callback::GenericSsoCallbackSettings;
use betterlite_config::microsoft_group_sync::Settings as GraphSettings;
use betterlite_config::microsoft_login::Settings as MicrosoftAttributes;
use betterlite_config::sections::sso_callback_input::Settings as GroupSettings;
use betterlite_config::sso_claims::ClaimAttributes;
use betterlite_server_base::request_host::RequestHost;
use cookie::Cookie;
use std::collections::BTreeMap;
use std::sync::Arc;

pub struct Backend<Rows, Redis, User> {
    pub login: SsoLoginEntryState,
    pub rows: Rows,
    pub redis: Option<Redis>,
    pub user: User,
    pub callback_settings: GenericSsoCallbackSettings,
    pub attributes: ClaimAttributes,
    pub jwt: JwtHandler,
    pub groups: GroupSettings,
    pub microsoft: MicrosoftAttributes,
    pub graph: GraphSettings,
    pub teams: Arc<dyn SsoTeamService>,
}

struct Exchange<'request> {
    callback: CallbackRequest<'request>,
    redirect: &'request str,
    client_id: &'request str,
}

#[async_trait]
impl<Rows, Redis, User> DebugFlow for Backend<Rows, Redis, User>
where
    Rows: SsoSettingsRows,
    Redis: VerifierCache,
    User: VerifierCache,
{
    async fn authorize(
        &self,
        request: Request,
        provider: LoginProvider,
        redirect: &str,
    ) -> Response {
        let secure = is_secure_request(&request, &self.login.trusted_network);
        match authorize(&self.login, provider, redirect, secure).await {
            Ok(response) => response,
            Err(response) => *response,
        }
    }

    async fn callback(
        &self,
        request: Request,
        provider: LoginProvider,
        redirect: &str,
    ) -> Result<Option<Claims>, SsoDebugError> {
        let host = RequestHost::read(request.uri(), request.headers());
        let url = format!(
            "{}://{}{}",
            host.scheme,
            host.authority,
            request
                .uri()
                .path_and_query()
                .map_or("/", |path| path.as_str())
        );
        let cookie = callback_cookie(&request, provider, self.login.settings.pkce.use_pkce);
        let sources = &self.login.settings.providers;
        let client_id = match provider {
            LoginProvider::Google => &sources.google_client_id,
            LoginProvider::Microsoft => &sources.microsoft_client_id,
            LoginProvider::Generic => &sources.generic_client_id,
        };
        let exchange = Exchange {
            callback: CallbackRequest {
                url: &url,
                sso_state_cookie: cookie.as_deref(),
            },
            redirect,
            client_id: client_id.as_deref().unwrap_or_default(),
        };
        self.run_exchange(provider, exchange).await.map(Some)
    }
}

impl<Rows, Redis, User> Backend<Rows, Redis, User>
where
    Rows: SsoSettingsRows,
    Redis: VerifierCache,
    User: VerifierCache,
{
    async fn run_exchange(
        &self,
        provider: LoginProvider,
        exchange: Exchange<'_>,
    ) -> Result<Claims, SsoDebugError> {
        let handler = if matches!(provider, LoginProvider::Generic) {
            sso_jwt_handler(&self.groups)
        } else {
            None
        };
        match prepare(self, provider, &exchange, handler.as_ref()) {
            Prepared::Raw(config) => raw::exchange(self, config, exchange.callback).await,
            Prepared::Generic(config) => get_generic_sso_response(
                &self.login.transport,
                &GenericSsoCallback {
                    url: exchange.callback.url,
                    sso_state_cookie: exchange.callback.sso_state_cookie,
                },
                &config,
                &self.rows,
                &PkceCaches {
                    redis: self.redis.as_ref(),
                    user: &self.user,
                },
            )
            .await
            .map_err(SsoDebugError::from)
            .and_then(generic_claims),
        }
    }
}

fn generic_claims(result: SsoExchangeResult) -> Result<Claims, SsoDebugError> {
    // The assertion is dropped with the exchange result; debug has no session or assertion store port.
    let access_token_claims = match result.access_token_payload {
        Some(payload) => serde_json::from_value(serde_json::to_value(payload)?)?,
        None => BTreeMap::new(),
    };
    Ok(Claims {
        parsed_by_proxy: serde_json::from_value(serde_json::to_value(result.identity)?)?,
        raw_claims: serde_json::from_value(serde_json::to_value(result.received_response)?)?,
        access_token_claims,
    })
}

fn callback_cookie(request: &Request, provider: LoginProvider, pkce: bool) -> Option<String> {
    let name = match provider {
        LoginProvider::Generic if pkce => OAUTH_STATE_COOKIE,
        LoginProvider::Google | LoginProvider::Microsoft | LoginProvider::Generic => {
            SSO_STATE_COOKIE
        }
    };
    let query = decode_oauth_callback_query(request.uri().query().unwrap_or_default().as_bytes());
    let state = query.state.as_deref()?;
    let cookie_header = request.headers().get(header::COOKIE)?;
    let text: String = cookie_header
        .as_bytes()
        .iter()
        .copied()
        .map(char::from)
        .collect();
    Cookie::split_parse(text)
        .filter_map(Result::ok)
        .filter(|cookie| cookie.name() == name)
        .last()
        .map(|cookie| {
            // B1628 emits Python cookie escapes; compare that encoding before returning the decoded state.
            if cookie.value() == quoted_cookie_value(state) {
                state.to_owned()
            } else {
                cookie.value_trimmed().to_owned()
            }
        })
}

mod tests;
