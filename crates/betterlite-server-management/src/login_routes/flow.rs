use axum::Json;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse as _, Response};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use betterlite_auth::trusted_network::request::{NetworkRequest, is_request_https};
use betterlite_auth::trusted_network::settings::TrustedNetworkSettings;
use betterlite_config::sections::login_return::Settings;
use betterlite_server_base::custom_url::CustomUrls;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Serialize;

use super::cache::{ExchangeCache, TokenResponse};
use super::error::{RouteError, authentication_failure};
use super::{TypedValue, decode_login_request};
use crate::login_return::cache::{
    LOGIN_CODE_PREFIX, LOGIN_CODE_TTL_SECONDS, LoginCaches, LoginCode,
};
use crate::login_return::cookie::{clear_return_cookie_header, session_cookie_header};
use crate::login_return::redirect::{ResumeRequest, resume_login};
use crate::login_throttle::throttle::LoginThrottle;
use crate::password_login::PasswordAuthenticator;
use crate::password_login::error::rejection;
use crate::sso_pkce::VerifierEntropy;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Route {
    Form,
    V2,
    V3,
    Exchange,
}

pub struct RequestContext<'request> {
    pub route: Route,
    pub base: &'request str,
    pub root: &'request str,
    pub return_to: Option<&'request [u8]>,
    pub network: NetworkRequest<'request>,
}

pub struct Flow<'deps, Redis, Local, Entropy> {
    pub settings: &'deps Settings,
    pub trusted: &'deps TrustedNetworkSettings,
    pub urls: &'deps CustomUrls,
    pub redis: Option<&'deps Redis>,
    pub local: &'deps Local,
    pub entropy: &'deps Entropy,
}

#[derive(Serialize)]
struct CodeResponse {
    code: String,
    expires_in: u64,
}

impl<Redis: ExchangeCache, Local: ExchangeCache, Entropy: VerifierEntropy>
    Flow<'_, Redis, Local, Entropy>
{
    pub async fn handle(
        &self,
        context: RequestContext<'_>,
        bytes: &[u8],
        auth: &dyn PasswordAuthenticator,
        throttle: &LoginThrottle,
    ) -> Response {
        let decoded = match check_enabled(context.route, self.settings)
            .and_then(|()| decode_login_request(bytes).map_err(RouteError::from))
        {
            Ok(decoded) => decoded,
            Err(error) => return error.into_response(),
        };
        if context.route == Route::Exchange {
            return self
                .exchange(&context, decoded)
                .await
                .unwrap_or_else(axum::response::IntoResponse::into_response);
        }
        let result = match auth
            .authenticate(
                decoded.username.expose_secret(),
                &decoded.password,
                throttle,
            )
            .await
        {
            Ok(result) => result,
            Err(error) => return authentication_failure(error, context.route == Route::Form),
        };
        let token = match auth.encode_session(&result, false) {
            Ok(token) => token,
            Err(error) => return RouteError::Login(error).into_response(),
        };
        self.success(&context, token)
            .await
            .unwrap_or_else(axum::response::IntoResponse::into_response)
    }

    async fn success(
        &self,
        context: &RequestContext<'_>,
        token: SecretString,
    ) -> Result<Response, RouteError> {
        let base = self.urls.custom_url(context.base, context.root);
        let redirect_url = format!("{}/ui?login=success", base.trim_end_matches('/'));
        if context.route == Route::V3 {
            return self.code(token, redirect_url).await;
        }
        if context.route == Route::Form {
            return self.form(context, token, redirect_url).await;
        }
        cookie_response(
            context,
            self.trusted,
            TokenResponse {
                token,
                redirect_url,
            },
        )
    }

    async fn code(
        &self,
        token: SecretString,
        redirect_url: String,
    ) -> Result<Response, RouteError> {
        let mut bytes = [0_u8; 32];
        self.entropy.fill(&mut bytes)?;
        let code = URL_SAFE_NO_PAD.encode(bytes);
        let key = format!("{LOGIN_CODE_PREFIX}{code}");
        let payload = LoginCode {
            token,
            redirect_url,
        };
        match self.redis {
            Some(redis) => redis.store(&key, &payload, LOGIN_CODE_TTL_SECONDS).await,
            None => {
                self.local
                    .store(&key, &payload, LOGIN_CODE_TTL_SECONDS)
                    .await
            }
        }
        .map_err(super::cache::CacheError::Store)?;
        Ok(Json(CodeResponse {
            code,
            expires_in: 60,
        })
        .into_response())
    }

    async fn form(
        &self,
        context: &RequestContext<'_>,
        token: SecretString,
        redirect_url: String,
    ) -> Result<Response, RouteError> {
        let destination = context.return_to.filter(|value| !value.is_empty());
        if destination.is_some() {
            let resumed = resume_login(
                ResumeRequest {
                    destination,
                    session_token: &token,
                    network: context.network,
                },
                self.settings,
                self.trusted,
                LoginCaches {
                    redis: self.redis,
                    user: self.local,
                },
                self.entropy,
            )
            .await;
            match resumed {
                Ok(Some(result)) => return redirect(result.location, result.set_cookies),
                Ok(None) => {}
                Err(_) => tracing::info!(
                    "Ignoring stale litellm_cp_return_to cookie; landing on dashboard"
                ),
            }
        }
        let mut cookies = vec![session_cookie_header(
            &token,
            is_request_https(&context.network, self.trusted),
        )];
        if destination.is_some() {
            cookies.push(clear_return_cookie_header());
        }
        redirect(redirect_url, cookies)
    }

    async fn exchange(
        &self,
        context: &RequestContext<'_>,
        decoded: TypedValue,
    ) -> Result<Response, RouteError> {
        let code = decoded
            .code
            .filter(|value| !value.expose_secret().is_empty())
            .ok_or_else(|| {
                RouteError::Proxy(Box::new(rejection(
                    400,
                    "code",
                    "A login code is required.",
                )))
            })?;
        let key = format!("{LOGIN_CODE_PREFIX}{}", code.expose_secret());
        let cached = match self.redis {
            Some(redis) => redis.read(&key).await?,
            None => self.local.read(&key).await?,
        }
        .ok_or_else(|| {
            RouteError::Proxy(Box::new(rejection(
                401,
                "code",
                "The login code is invalid or expired.",
            )))
        })?;
        match self.redis {
            Some(redis) => redis.delete(&key).await?,
            None => self.local.delete(&key).await?,
        }
        cookie_response(context, self.trusted, cached.fields()?)
    }
}

fn cookie_response(
    context: &RequestContext<'_>,
    trusted: &TrustedNetworkSettings,
    payload: TokenResponse,
) -> Result<Response, RouteError> {
    let cookie = HeaderValue::try_from(session_cookie_header(
        &payload.token,
        is_request_https(&context.network, trusted),
    ))?;
    let mut response = Json(payload).into_response();
    response.headers_mut().append(header::SET_COOKIE, cookie);
    Ok(response)
}

fn redirect(location: String, cookies: Vec<String>) -> Result<Response, RouteError> {
    let mut response = StatusCode::SEE_OTHER.into_response();
    response
        .headers_mut()
        .insert(header::LOCATION, HeaderValue::try_from(location)?);
    for cookie in cookies {
        response
            .headers_mut()
            .append(header::SET_COOKIE, HeaderValue::try_from(cookie)?);
    }
    Ok(response)
}

pub fn check_enabled(route: Route, settings: &Settings) -> Result<(), RouteError> {
    if matches!(route, Route::V3 | Route::Exchange)
        && settings
            .control_plane_url
            .as_ref()
            .is_none_or(String::is_empty)
    {
        let mut exception = rejection(404, "control_plane_url", "Control-plane login is disabled.");
        exception.error_type = "not_found_error".to_owned();
        return Err(RouteError::Proxy(Box::new(exception)));
    }
    Ok(())
}
