use axum::Json;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::oauth_client::error::OAuthErrorResponse;
use betterlite_error::envelope::{ErrorObject, ErrorResponse, WireField};
use betterlite_error::proxy_exception::ProxyException;
use serde::Serialize;

use crate::saml_entrypoints::error::internal_error;
use betterlite_server_base::docs_routes::redirect_location;

#[derive(Serialize)]
struct DetailBody<'detail> {
    detail: &'detail str,
}

// HTTPException's {"detail": ...} body under the status the route chose
#[must_use]
pub fn detail(status: StatusCode, detail: &str) -> Response {
    let mut response = Json(DetailBody { detail }).into_response();
    *response.status_mut() = status;
    response
}

// RedirectResponse(login_uri, 303): the Location is quoted as Starlette does, then the branch's cookies follow
#[must_use]
pub fn redirect(location: &str, cookies: &[String]) -> Response {
    let Ok(quoted) = HeaderValue::from_str(&redirect_location(None, location)) else {
        tracing::error!("the SSO redirect location is not a valid header value");
        return internal_error();
    };
    let mut response = StatusCode::SEE_OTHER.into_response();
    response.headers_mut().insert(header::LOCATION, quoted);
    for cookie in cookies {
        let Ok(value) = HeaderValue::from_str(cookie) else {
            tracing::error!("the SSO login cookie is not a valid header value");
            return internal_error();
        };
        response.headers_mut().append(header::SET_COOKIE, value);
    }
    response
}

// openai_exception_handler: {"error": to_dict()} with the status the exception's code names
#[must_use]
pub fn proxy_exception(exception: &ProxyException) -> Response {
    let status = exception
        .code
        .parse::<u16>()
        .map_or(StatusCode::INTERNAL_SERVER_ERROR, |code| {
            StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
        });
    proxy_like(
        status,
        &exception.message,
        exception.error_type.clone(),
        exception.param.clone(),
        exception.code.clone(),
    )
}

#[must_use]
pub fn oauth_shape(shape: OAuthErrorResponse, message: &str) -> Response {
    let status = StatusCode::from_u16(shape.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    proxy_like(
        status,
        message,
        shape.error_type.to_string(),
        shape.param.map(str::to_owned),
        shape.code.to_owned(),
    )
}

fn proxy_like(
    status: StatusCode,
    message: &str,
    error_type: String,
    param: Option<String>,
    code: String,
) -> Response {
    let body = ErrorResponse {
        error: ErrorObject {
            message: message.to_owned(),
            error_type: WireField::Text(error_type),
            param: param.map_or(WireField::Null, WireField::Text),
            code: WireField::Text(code),
        },
    };
    (status, Json(body)).into_response()
}
