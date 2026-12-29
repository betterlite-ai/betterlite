use std::net::SocketAddr;

use axum::body::Bytes;
use axum::extract::{ConnectInfo, OriginalUri};
use betterlite_auth::auth_errors::conversion::{AuthFailure as GateAuth, as_proxy_exception};
use betterlite_auth::auth_key_lookup::error::KeyLookupError;
use betterlite_auth::trusted_network::request::{
    NetworkRequest, get_mcp_client_ip, is_request_from_trusted_proxy,
};
use betterlite_auth::trusted_network::settings::TrustedNetworkSettings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_mcp::oauth_resource::base_url::{RequestOrigin, get_request_base_url};
use betterlite_mcp::oauth_resource::challenge::route_relative_request_path;
use betterlite_mcp::request_headers::raw_headers::DuplicateAuthorization;
use betterlite_server_base::middleware::request_root_paths::get_request_root_path;
use betterlite_server_base::request_host::RequestHost;
use betterlite_server_mcp::mcp::admission_fallback::challenge::ChallengeContext;
use betterlite_server_mcp::mcp::live_admission::{
    AdmissionRejection, AdmissionRequest, gate_rejection::GateRejection,
};
use betterlite_server_mcp::mcp::request_admission::{
    Admitted, AuthFailure, McpRequest, RequestAdmissionError,
};
use betterlite_server_mcp::mcp::transport_checks::McpHttpError;
use betterlite_server_mcp::mcp::transport_handler::{
    AdmitRequest, errors::Failure, shared::RequestFacts,
};
use futures_util::FutureExt as _;
use http::{request::Parts, uri::Authority};

use super::{Ports, ports::ProdPorts};

fn network<'request>(
    parts: &'request Parts,
    peer: Option<&'request str>,
) -> NetworkRequest<'request> {
    let header = |name: &str| parts.headers.get(name)?.to_str().ok();
    NetworkRequest {
        peer,
        x_forwarded_for: header("x-forwarded-for"),
        x_forwarded_proto: header("x-forwarded-proto"),
        host: header("host").or_else(|| parts.uri.authority().map(Authority::as_str)),
        scheme: parts.uri.scheme_str().unwrap_or("http"),
    }
}

fn peer(parts: &Parts) -> Option<String> {
    parts
        .extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|info| info.0.ip().to_string())
}

pub(crate) fn client_ip(parts: &Parts, settings: &TrustedNetworkSettings) -> Option<String> {
    let source = peer(parts);
    let incoming = network(parts, source.as_deref());
    get_mcp_client_ip(&incoming, settings)
}

pub(super) fn facts(parts: &Parts, settings: &TrustedNetworkSettings, root: &str) -> RequestFacts {
    let source = peer(parts);
    let incoming = network(parts, source.as_deref());
    let effective = get_request_root_path(&parts.extensions, root);
    let base = RequestHost::read(&parts.uri, &parts.headers).base_url(&effective);
    let header = |name: &str| parts.headers.get(name)?.to_str().ok();
    let origin = RequestOrigin {
        base_url: &base,
        x_forwarded_proto: incoming.x_forwarded_proto,
        x_forwarded_host: header("x-forwarded-host"),
        x_forwarded_port: header("x-forwarded-port"),
        from_trusted_proxy: is_request_from_trusted_proxy(&incoming, settings),
    };
    let base_url = get_request_base_url(&settings.proxy_base_url, &origin).unwrap_or(base);
    let original_uri = parts.extensions.get::<OriginalUri>();
    RequestFacts {
        base_url,
        route_path: route_relative_request_path(
            original_uri.map(|original| original.0.path()),
            parts.uri.path(),
            None,
            Some(&effective),
        ),
        root_path: root.to_owned(),
        effective_root_path: effective,
    }
}

pub(super) async fn admit(
    runtime: &ProdPorts,
    tools: &Ports,
    request: AdmitRequest<'_>,
) -> Result<Admitted, Failure> {
    let callers = tools
        .mcp
        .identity
        .callers
        .as_ref()
        .map_err(|error| Failure::Other(error.to_string()))?;
    let parts = request.parts;
    let input = facts(parts, &runtime.network, &runtime.root);
    let address = client_ip(parts, &runtime.network);
    let headers: Vec<_> = parts
        .headers
        .iter()
        .map(|(name, value)| (name.as_str().as_bytes(), value.as_bytes()))
        .collect();
    let admission = AdmissionRequest {
        route: request.route.to_owned(),
        method: parts.method.clone(),
        headers: parts.headers.clone(),
        client_ip: address.clone(),
        body: Bytes::new(),
    };
    let call = McpRequest {
        headers: &headers,
        route: request.route,
        client_ip: address.as_deref(),
        challenge: challenge(&input, request.route),
        admission,
        registry: &tools.mcp.core.registry.servers,
    };
    callers
        .admit_mcp_request(call)
        .boxed()
        .await
        .map_err(failure)
}

fn challenge<'req>(input: &'req RequestFacts, route: &'req str) -> ChallengeContext<'req> {
    ChallengeContext {
        proxy_base_url: None,
        origin: RequestOrigin {
            base_url: &input.base_url,
            x_forwarded_proto: None,
            x_forwarded_host: None,
            x_forwarded_port: None,
            from_trusted_proxy: false,
        },
        server_root_path: &input.root_path,
        original_path: Some(&input.route_path),
        path: route,
        app_root_path: None,
        root_path: None,
    }
}

const fn http_error(status: u16, detail: JsonValue) -> Failure {
    Failure::Http(McpHttpError {
        status,
        detail,
        headers: Vec::new(),
    })
}

type Error = RequestAdmissionError<KeyLookupError, GateRejection>;

fn failure(error: Error) -> Failure {
    match error {
        Error::Headers(duplicate) => http_error(
            DuplicateAuthorization::STATUS.as_u16(),
            JsonValue::String(duplicate.to_string()),
        ),
        Error::Http { status, detail } => http_error(status, detail),
        Error::Challenge(response) => Failure::Http(response),
        Error::Auth(AuthFailure::Http {
            status,
            detail,
            headers,
        }) => Failure::Http(McpHttpError {
            status,
            detail,
            headers,
        }),
        Error::Auth(AuthFailure::Proxy { code, message }) => Failure::Proxy {
            code,
            message,
            headers: Vec::new(),
        },
        Error::Auth(AuthFailure::Unclassified(message)) => Failure::Other(message),
        Error::Reload(reload) => http_error(reload.status(), JsonValue::String(reload.to_string())),
        Error::Anonymous(_source) => Failure::Other("MCP principal unavailable".to_owned()),
        Error::Live(AdmissionRejection::Http { status, detail }) => {
            http_error(status, JsonValue::String(detail))
        }
        Error::Live(AdmissionRejection::Gate(GateRejection::Body(source))) => {
            http_error(source.facts().status, JsonValue::String(source.to_string()))
        }
        Error::Live(AdmissionRejection::Gate(GateRejection::Auth(auth))) => proxy_failure(&auth),
        Error::Live(AdmissionRejection::Subject(_) | AdmissionRejection::KeyRead(_)) => {
            Failure::Other("MCP credential unavailable".to_owned())
        }
    }
}

fn proxy_failure(auth: &GateAuth) -> Failure {
    let client = as_proxy_exception(auth);
    let exception = client.exception();
    Failure::Proxy {
        code: Some(exception.code.clone()),
        message: exception.message.clone(),
        headers: exception
            .headers
            .iter()
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect(),
    }
}

mod tests;
