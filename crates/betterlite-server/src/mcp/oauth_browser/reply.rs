pub(crate) mod cookies;

use std::net::SocketAddr;

use axum::Json;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::trusted_network::request::{
    NetworkRequest, get_mcp_client_ip, is_request_from_trusted_proxy,
};
use betterlite_auth::trusted_network::settings::TrustedNetworkSettings;
use betterlite_mcp::gateway_authorize::reply::{GatewayReply, RequestView};
use betterlite_mcp::gateway_dcr::oauth_error::{OauthError, OauthErrorResponse as _};
use betterlite_mcp::oauth_resource::base_url::{RequestOrigin, get_request_base_url};
use indexmap::IndexMap;

use self::cookies::{append_cookies, cookie_pairs};
use super::OauthBrowserError;
use crate::docs_routes::redirect_location;
use crate::mcp::oauth_routes::ports::{FlowBody, FlowReply, RequestParts};
use crate::request_host::RequestHost;

struct ProxyHeaders {
    peer: Option<String>,
    forwarded_for: Option<String>,
    forwarded_proto: Option<String>,
    forwarded_host: Option<String>,
    forwarded_port: Option<String>,
    host: Option<String>,
}

impl ProxyHeaders {
    fn read(parts: &Parts) -> Self {
        Self {
            peer: parts
                .extensions
                .get::<ConnectInfo<SocketAddr>>()
                .map(|info| info.0.ip().to_string()),
            forwarded_for: header_text(&parts.headers, "x-forwarded-for"),
            forwarded_proto: header_text(&parts.headers, "x-forwarded-proto"),
            forwarded_host: header_text(&parts.headers, "x-forwarded-host"),
            forwarded_port: header_text(&parts.headers, "x-forwarded-port"),
            host: header_text(&parts.headers, "host"),
        }
    }

    fn network<'request>(&'request self, scheme: &'request str) -> NetworkRequest<'request> {
        NetworkRequest {
            peer: self.peer.as_deref(),
            x_forwarded_for: self.forwarded_for.as_deref(),
            x_forwarded_proto: self.forwarded_proto.as_deref(),
            host: self.host.as_deref(),
            scheme,
        }
    }
}

pub(crate) struct RequestContext {
    pub(crate) snapshot: RequestParts,
    pub(crate) base_url: String,
    pub(crate) view: RequestView,
}

pub(crate) fn request_context(parts: &Parts, settings: &TrustedNetworkSettings) -> RequestContext {
    let forwarded = ProxyHeaders::read(parts);
    let scheme = parts.uri.scheme_str().unwrap_or_default();
    let base = RequestHost::read(&parts.uri, &parts.headers).base_url("");
    let network = forwarded.network(scheme);
    let client_ip = get_mcp_client_ip(&network, settings);
    let origin = RequestOrigin {
        base_url: &base,
        x_forwarded_proto: forwarded.forwarded_proto.as_deref(),
        x_forwarded_host: forwarded.forwarded_host.as_deref(),
        x_forwarded_port: forwarded.forwarded_port.as_deref(),
        from_trusted_proxy: is_request_from_trusted_proxy(&network, settings),
    };
    let base_url = get_request_base_url(&settings.proxy_base_url, &origin)
        .unwrap_or_else(|_error| base.trim_end_matches('/').to_owned());
    let snapshot = RequestParts {
        method: parts.method.as_str().to_owned(),
        uri: parts.uri.clone(),
        headers: parts.headers.clone(),
        client_ip,
    };
    let view = request_view(&snapshot, &base_url);
    RequestContext {
        snapshot,
        base_url,
        view,
    }
}

// Starlette reads a header as latin-1 text, so a byte over 127 still reaches the flow
fn header_text(headers: &HeaderMap, name: &str) -> Option<String> {
    headers.get(name).map(|value| {
        value
            .as_bytes()
            .iter()
            .map(|byte| char::from(*byte))
            .collect()
    })
}

// Python reads an empty string as absent, and the OAuth params the browser routes read all default to it
pub(crate) const fn non_empty(value: Option<&str>) -> Option<&str> {
    match value {
        Some(text) if !text.is_empty() => Some(text),
        Some(_) | None => None,
    }
}

pub(crate) fn request_view(parts: &RequestParts, base_url: &str) -> RequestView {
    RequestView {
        base_url: base_url.to_owned(),
        path: parts.uri.path().to_owned(),
        query: parts.uri.query().map(str::to_owned),
        cookies: cookie_pairs(&parts.headers),
    }
}

pub(crate) struct QueryValues {
    values: IndexMap<String, String>,
}

impl QueryValues {
    pub(crate) fn read(parts: &RequestParts) -> Self {
        let values = form_urlencoded::parse(parts.uri.query().unwrap_or_default().as_bytes())
            .map(|(name, value)| (name.into_owned(), value.into_owned()))
            .collect();
        Self { values }
    }

    pub(crate) fn require(&self, fields: &'static [&'static str]) -> Result<(), OauthBrowserError> {
        let missing: Vec<&'static str> = fields
            .iter()
            .copied()
            .filter(|field| self.text(field).is_none())
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        Err(OauthBrowserError::MissingQuery { fields: missing })
    }

    pub(crate) fn text(&self, field: &str) -> Option<&str> {
        if let Some(value) = self.values.get(field) {
            return Some(value.as_str());
        }
        None
    }
}

pub(crate) fn flow_response(reply: FlowReply) -> Response {
    let FlowReply {
        status,
        headers,
        body,
    } = reply;
    let mut response = match body {
        FlowBody::Json(value) => (status, Json(value)).into_response(),
        FlowBody::Redirect => (status, Body::empty()).into_response(),
    };
    for (name, value) in &headers {
        response.headers_mut().append(name.clone(), value.clone());
    }
    response
}

pub(crate) fn gateway_response(reply: GatewayReply) -> Response {
    match reply {
        GatewayReply::Redirect {
            location,
            set_cookie,
            delete_cookie,
        } => {
            let mut response = redirect_response(StatusCode::SEE_OTHER, &location);
            append_cookies(
                &mut response,
                set_cookie.as_deref(),
                delete_cookie.as_deref(),
            );
            response
        }
        GatewayReply::Html {
            body,
            headers,
            set_cookie,
            delete_cookie,
        } => {
            let mut response = html_response(StatusCode::OK, body);
            for (name, value) in headers {
                append_named(&mut response, &name, &value);
            }
            append_cookies(
                &mut response,
                set_cookie.as_deref(),
                delete_cookie.as_deref(),
            );
            response
        }
        GatewayReply::Json { body, headers } => {
            let mut response = Json(body).into_response();
            for (name, value) in headers {
                append_named(&mut response, &name, &value);
            }
            response
        }
        GatewayReply::Error(error) => oauth_error_response(&error),
    }
}

pub(crate) fn oauth_error_response(error: &OauthError) -> Response {
    let status = StatusCode::from_u16(error.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut response = (status, Json(error.body())).into_response();
    for (name, value) in error.headers() {
        append_named(&mut response, name, value);
    }
    response
}

pub(crate) fn redirect_response(status: StatusCode, location: &str) -> Response {
    let mut response = (status, Body::empty()).into_response();
    let quoted = redirect_location(None, location);
    if let Ok(value) = HeaderValue::from_str(&quoted) {
        response.headers_mut().insert(header::LOCATION, value);
    }
    response
}

pub(crate) fn html_response(status: StatusCode, body: String) -> Response {
    let mut response = (status, body).into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    response
}

pub(crate) fn append_named(response: &mut Response, name: &str, value: &str) {
    let Ok(header_name) = HeaderName::from_bytes(name.as_bytes()) else {
        return;
    };
    let Ok(header_value) = HeaderValue::from_str(value) else {
        return;
    };
    response.headers_mut().append(header_name, header_value);
}

mod tests;
