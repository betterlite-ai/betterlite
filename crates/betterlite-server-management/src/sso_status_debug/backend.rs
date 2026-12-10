use super::{DebugFlow, error::Error, projection::Claims};
use crate::generic_sso_callback::{
    GenericSsoCallback, GenericSsoConfig, SsoExchangeResult, get_generic_sso_response,
};
use crate::google_sso::{
    GoogleCallback, GoogleSsoConfig, GoogleSsoResponse, get_google_callback_response,
};
use crate::microsoft_group_sync::defaults::TeamDefaults;
use crate::microsoft_group_sync::service::GraphSync;
use crate::microsoft_group_sync::teams::SsoTeamService;
use crate::microsoft_login::{LoginConfig, LoginContext, LoginResponse, microsoft_callback};
use crate::sso_callback_input::{query::decode_oauth_callback_query, sso_jwt_handler};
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
use betterlite_models::controls::json_value::JsonValue;
use betterlite_server_base::request_host::RequestHost;
use cookie::Cookie;
use serde::Serialize;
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
    ) -> Result<Option<Claims>, Error> {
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
    async fn google(&self, exchange: Exchange<'_>) -> Result<Claims, Error> {
        match get_google_callback_response(
            &self.login.transport,
            &GoogleSsoConfig {
                client_id: exchange.client_id.to_owned(),
                redirect_url: exchange.redirect.to_owned(),
                client_secret: self.login.settings.google.client_secret.clone(),
                discovery_url: self.login.google.discovery_url.clone(),
                allow_insecure_http: self.login.google.allow_insecure_http,
            },
            &GoogleCallback {
                url: exchange.callback.url,
                sso_state_cookie: exchange.callback.sso_state_cookie,
            },
            true,
        )
        .await?
        {
            GoogleSsoResponse::Raw(raw) => raw_claims(&raw),
            GoogleSsoResponse::Converted(identity) => raw_claims(&identity),
        }
    }

    async fn microsoft(&self, exchange: Exchange<'_>) -> Result<Claims, Error> {
        let graph = GraphSync {
            transport: &self.login.transport,
            settings: &self.graph,
            defaults: self
                .graph
                .default_team_params
                .as_ref()
                .map(TeamDefaults::Dictionary),
            teams: self.teams.as_ref(),
        };
        let config = LoginConfig {
            sso: &self.login.settings.microsoft,
            attributes: &self.microsoft,
            client_id: exchange.client_id,
            redirect_url: exchange.redirect,
        };
        let result = microsoft_callback(
            &graph,
            &config,
            exchange.callback,
            &mut LoginContext::default(),
            true,
        )
        .await?;
        match result {
            LoginResponse::Raw(raw) => raw_claims(&raw),
            LoginResponse::Converted(identity) => raw_claims(&identity),
        }
    }

    async fn run_exchange(
        &self,
        provider: LoginProvider,
        exchange: Exchange<'_>,
    ) -> Result<Claims, Error> {
        match provider {
            LoginProvider::Google => self.google(exchange).await,
            LoginProvider::Microsoft => self.microsoft(exchange).await,
            LoginProvider::Generic => {
                let handler = sso_jwt_handler(&self.groups);
                generic_claims(
                    get_generic_sso_response(
                        &self.login.transport,
                        &GenericSsoCallback {
                            url: exchange.callback.url,
                            sso_state_cookie: exchange.callback.sso_state_cookie,
                        },
                        &GenericSsoConfig {
                            client_id: exchange.client_id,
                            redirect_url: exchange.redirect,
                            sources: &self.login.settings.mappings,
                            pkce: &self.login.settings.pkce,
                            callback_settings: &self.callback_settings,
                            attributes: &self.attributes,
                            jwt_handler: &self.jwt,
                            sso_jwt_handler: handler.as_ref(),
                        },
                        &self.rows,
                        &PkceCaches {
                            redis: self.redis.as_ref(),
                            user: &self.user,
                        },
                    )
                    .await?,
                )
            }
        }
    }
}

fn generic_claims(result: SsoExchangeResult) -> Result<Claims, Error> {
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

fn raw_claims<T: Serialize>(value: &T) -> Result<Claims, Error> {
    Ok(Claims {
        parsed_by_proxy: serde_json::from_value(serde_json::to_value(value)?)?,
        raw_claims: BTreeMap::new(),
        access_token_claims: BTreeMap::new(),
    })
}

fn callback_cookie(request: &Request, provider: LoginProvider, pkce: bool) -> Option<String> {
    let name = match provider {
        LoginProvider::Generic if pkce => "litellm_oauth_state",
        LoginProvider::Google | LoginProvider::Microsoft | LoginProvider::Generic => "sso_state",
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
