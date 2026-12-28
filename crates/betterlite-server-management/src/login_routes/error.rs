use axum::http::header::{CONTENT_TYPE, InvalidHeaderValue};
use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use betterlite_error::proxy_exception::ProxyException;
use betterlite_server_base::error_body::denial_response;
use thiserror::Error;

use super::DecodeError;
use super::cache::CacheError;
use crate::password_login::error::{LoginError, rejection};
use crate::user_update::error::UserUpdateError;

#[derive(Debug, Error)]
pub enum RouteError {
    #[error("login failed")]
    Login(#[from] LoginError),
    #[error("login request cannot be decoded")]
    Decode(#[from] DecodeError),
    #[error("login code cache failed")]
    Cache(#[from] CacheError),
    #[error("response header is invalid")]
    Header(#[from] InvalidHeaderValue),
    #[error("login code entropy failed")]
    Entropy(#[from] getrandom::Error),
    #[error("login request refused")]
    Proxy(#[from] Box<ProxyException>),
}

impl IntoResponse for RouteError {
    fn into_response(self) -> Response {
        let exception = match self {
            Self::Proxy(proxy)
            | Self::Login(
                LoginError::Proxy(proxy) | LoginError::User(UserUpdateError::Proxy(proxy)),
            )
            | Self::Cache(CacheError::Proxy(proxy)) => *proxy,
            Self::Login(LoginError::User(UserUpdateError::Http { status, detail })) => {
                rejection(i64::from(status), "None", &detail.message())
            }
            Self::Decode(DecodeError::Limit) => {
                rejection(413, "body", "Login request exceeds its limits.")
            }
            Self::Login(_)
            | Self::Decode(_)
            | Self::Cache(_)
            | Self::Header(_)
            | Self::Entropy(_) => rejection(500, "None", "Login failed."),
        };
        let mut response = denial_response(&exception);
        for (name, value) in &exception.headers {
            if let (Ok(header), Ok(content)) = (
                HeaderName::try_from(name.as_str()),
                HeaderValue::try_from(value.as_str()),
            ) {
                response.headers_mut().append(header, content);
            }
        }
        response
    }
}

pub(super) fn authentication_failure(error: LoginError, form: bool) -> Response {
    if form
        && let LoginError::Proxy(proxy) = &error
        && proxy.code == "429"
    {
        let retry = proxy
            .headers
            .get("Retry-After")
            .map_or("30", String::as_str);
        let text = retry
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;");
        let mut response = RouteError::Login(error).into_response();
        let html = format!(
            "<html><body><h1>Too many sign-in attempts</h1><p>Try again in about {text} seconds</p></body></html>"
        );
        let rendered = (StatusCode::TOO_MANY_REQUESTS, Html(html)).into_response();
        *response.body_mut() = rendered.into_body();
        response.headers_mut().insert(
            CONTENT_TYPE,
            HeaderValue::from_static("text/html; charset=utf-8"),
        );
        return response;
    }
    RouteError::Login(error).into_response()
}
